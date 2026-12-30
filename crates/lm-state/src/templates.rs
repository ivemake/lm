//! Discover Markdown prompt templates and expand a selected template for a run.
use std::{
    collections::BTreeMap,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use lm_core::{Cancellation, Error, Result};
use regex::Regex;
use rustix::fs::{Dir, Mode, OFlags, open, openat};
use serde::Deserialize;

use crate::{config::ConfigPaths, context::Context, frontmatter::split_at_closing_delimiter};

const MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct Metadata {
    pub argument_hint: String,
    pub description: String,
}

fn valid_name(name: &str) -> bool {
    Path::new(name).file_name() == Some(name.as_ref())
}

struct TemplateDir {
    dir: File,
    path: PathBuf,
}

// Open scopes lazily, highest priority first. A successful named lookup must
// not depend on any other templates or even on the health of lower scopes.
fn directories<'a>(
    paths: &'a ConfigPaths,
    context: Option<&'a Context>,
) -> Result<impl Iterator<Item = Result<TemplateDir>> + 'a> {
    let global = paths
        .global
        .parent()
        .ok_or_else(|| Error::Message("missing global config directory".into()))?;
    Ok(context
        .map(|c| (c.lm_dir.as_path(), true))
        .into_iter()
        .chain([(global, false)])
        .filter_map(|(parent, project)| TemplateDir::open(parent, project).transpose()))
}

impl TemplateDir {
    fn open(parent: &Path, project: bool) -> Result<Option<Self>> {
        let path = parent.join("templates");
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        // The global config parent may link to a dotfiles directory. Neither
        // the project parent nor a templates child may be a symlink.
        let dir = open(
            parent,
            if project {
                flags | OFlags::NOFOLLOW
            } else {
                flags
            },
            Mode::empty(),
        )
        .and_then(|fd| openat(fd, "templates", flags | OFlags::NOFOLLOW, Mode::empty()));
        match dir {
            Ok(fd) => Ok(Some(Self {
                dir: fd.into(),
                path,
            })),
            Err(rustix::io::Errno::NOENT) => Ok(None),
            Err(e) => Err(Error::io("open template directory", path, e.into())),
        }
    }

    fn file(&self, filename: &str) -> rustix::io::Result<File> {
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        openat(&self.dir, filename, flags, Mode::empty()).map(File::from)
    }
}

fn load<T>(
    file: File,
    path: &Path,
    select: impl FnOnce(Metadata, &str) -> std::result::Result<T, String>,
) -> Result<T> {
    if !file
        .metadata()
        .map_err(|e| Error::io("inspect", path, e))?
        .is_file()
    {
        return Err(Error::Message(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let mut text = String::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|e| Error::io("read", path, e))?;
    if text.len() > MAX_BYTES {
        return Err(Error::Message(format!(
            "template {} exceeds 4 MiB",
            path.display()
        )));
    }
    parse(&text)
        .and_then(|(metadata, body)| select(metadata, body))
        .map_err(|e| Error::Message(format!("invalid template {}: {e}", path.display())))
}

#[derive(Debug)]
pub struct Expansion {
    pub text: String,
    /// Whether a placeholder selected the supplied first argument.
    pub used_first_arg: bool,
}

pub fn resolve(
    paths: &ConfigPaths,
    context: Option<&Context>,
    name: &str,
    args: &[&str],
) -> Result<Expansion> {
    if !valid_name(name) {
        return Err(Error::Message(format!(
            "expected a template name, not a path: {name:?}"
        )));
    }
    let filename = format!("{name}.md");
    for dir in directories(paths, context)? {
        let dir = dir?;
        let path = dir.path.join(&filename);
        match dir.file(&filename) {
            Ok(file) => return load(file, &path, |_, body| expand(body, args)),
            Err(rustix::io::Errno::NOENT) => continue,
            Err(e) => return Err(Error::io("open template", path, e.into())),
        }
    }
    Err(Error::Message(format!(
        "template {name:?} not found; expected templates/{filename} in the project or global lm configuration"
    )))
}

/// The effective catalog, ordered by the name accepted by `resolve`.
pub async fn list(
    paths: &ConfigPaths,
    context: Option<&Context>,
    cancellation: &Cancellation,
) -> Result<BTreeMap<String, Metadata>> {
    let paths = paths.clone();
    let context = context.cloned();
    let cancellation = cancellation.clone();
    tokio::task::spawn_blocking(move || {
        let check_cancel = || {
            if cancellation.is_cancelled() {
                Err(Error::Interrupted)
            } else {
                Ok(())
            }
        };
        check_cancel()?;
        let mut catalog = BTreeMap::new();
        for dir in directories(&paths, context.as_ref())? {
            let dir = dir?;
            let list_error = |e: rustix::io::Errno| Error::io("list", &dir.path, e.into());
            for entry in Dir::read_from(&dir.dir).map_err(list_error)? {
                check_cancel()?;
                let entry = entry.map_err(list_error)?;
                let Ok(filename) = entry.file_name().to_str() else {
                    continue;
                };
                let Some(name) = filename.strip_suffix(".md").filter(|name| valid_name(name))
                else {
                    continue;
                };
                if catalog.contains_key(name) {
                    continue;
                }
                let path = dir.path.join(filename);
                let file = dir
                    .file(filename)
                    .map_err(|e| Error::io("open template", &path, e.into()))?;
                catalog.insert(name.to_owned(), load(file, &path, |meta, _| Ok(meta))?);
            }
        }
        check_cancel()?;
        Ok(catalog)
    })
    .await
    .map_err(|e| Error::Message(format!("template listing worker failed: {e}")))?
}

fn parse(text: &str) -> std::result::Result<(Metadata, &str), String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some((_, rest)) = text
        .split_once('\n')
        .filter(|(opening, _)| opening.trim_end() == "---")
    else {
        return Ok((Metadata::default(), text));
    };
    let (yaml, body) =
        split_at_closing_delimiter(rest).ok_or("missing closing frontmatter delimiter")?;
    let options = serde_saphyr::options! { no_schema: true, strict_booleans: true };
    let metadata = serde_saphyr::from_str_with_options::<Option<Metadata>>(yaml, options)
        .map_err(|e| format!("invalid YAML frontmatter: {e}"))?
        .unwrap_or_default();
    Ok((metadata, body))
}

fn expand(text: &str, args: &[&str]) -> std::result::Result<Expansion, String> {
    static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"\$\{(?<target>[0-9]+|ARGUMENTS|@):-(?<default>[^}]*)\}",
            r"|\$\{@:(?<start>[0-9]+)(?::(?<length>[0-9]+))?\}",
            r"|\$(?<simple>ARGUMENTS|@|[0-9]+)",
        ))
        .expect("valid Pi placeholder grammar")
    });
    let number = |s: &str| s.parse::<usize>().unwrap_or(usize::MAX);
    let mut used_first_arg = false;
    let mut output = String::new();
    let mut end = 0;
    for token in TOKENS.captures_iter(text) {
        let span = token.get(0).unwrap();
        output.push_str(&text[end..span.start()]);
        // Use the same range for substitution and for tracking argument use.
        let (start, count) = if let Some(start) = token.name("start") {
            (
                number(start.as_str()).saturating_sub(1),
                token
                    .name("length")
                    .map_or(usize::MAX, |n| number(n.as_str())),
            )
        } else {
            let target = token
                .name("target")
                .or_else(|| token.name("simple"))
                .unwrap();
            match target.as_str() {
                "@" | "ARGUMENTS" => (0, usize::MAX),
                index => (number(index).checked_sub(1).unwrap_or(usize::MAX), 1),
            }
        };
        let start = start.min(args.len());
        let selected = &args[start..start.saturating_add(count).min(args.len())];
        used_first_arg |= start == 0 && !selected.is_empty();
        match selected {
            [] | [""] => output.push_str(token.name("default").map_or("", |m| m.as_str())),
            [arg] => output.push_str(arg),
            args => output.push_str(&args.join(" ")),
        }
        end = span.end();
        if output.len() > MAX_BYTES {
            return Err("expanded prompt exceeds 4 MiB".into());
        }
    }
    if output.len() + text[end..].len() > MAX_BYTES {
        return Err("expanded prompt exceeds 4 MiB".into());
    }
    output.push_str(&text[end..]);
    Ok(Expansion {
        text: output,
        used_first_arg,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn expands_pi_tokens_in_one_pass() {
        let args = [
            "API stability",
            "$1",
            "",
            "4",
            "5",
            "6",
            "7",
            "8",
            "9",
            "ten",
        ];
        let text =
            "$1 [$2] $10 <$11> ${2:-fallback} ${3:-$1} ${@:2:2}|${@:9}|${@:20}|${@:1:0} $HOME\n";
        assert_eq!(
            expand(text, &args).unwrap().text,
            "API stability [$1] ten <> $1 $1 $1 |9 ten|| $HOME\n"
        );
        for token in [
            "$@",
            "$ARGUMENTS",
            "${@:-none}",
            "${ARGUMENTS:-none}",
            "${@:0}",
        ] {
            assert_eq!(expand(token, &args).unwrap().text, args.join(" "));
        }
        assert_eq!(
            expand("$1|$@|${1:-correctness}|${@:-all}", &[])
                .unwrap()
                .text,
            "||correctness|all"
        );
    }

    #[test]
    fn reports_whether_substitution_includes_the_first_argument() {
        let body = "  $2\n";
        for token in [
            "$1",
            "$@",
            "$ARGUMENTS",
            "${1:-other}",
            "${@:-other}",
            "${@:1:1}",
            "${@:0}",
        ] {
            let expansion = expand(token, &[body]).unwrap();
            assert!(expansion.used_first_arg, "{token}");
            assert_eq!(expansion.text, body);
        }
        for token in ["plain", "$2", "$0", "${2:-$1}", "${@:2}", "${@:1:0}"] {
            assert!(!expand(token, &[body]).unwrap().used_first_arg, "{token}");
        }
    }

    #[test]
    fn strips_only_initial_metadata() {
        let markdown = "\r\nReview $1.\r\n---\r\n";
        let header = "---\r\ndescription: Review changes\r\nargument-hint: '[focus]'\r\n---\r\n";
        assert_eq!(parse(&format!("{header}{markdown}")).unwrap().1, markdown);
        assert_eq!(parse(markdown).unwrap().1, markdown);
        assert_eq!(parse("\u{feff}---\n---\nbody").unwrap().1, "body");
        assert!(parse("---\ndescription: [\n---\n").is_err());
        assert!(parse("---\ndescription: Unclosed").is_err());
    }

    #[test]
    fn explicit_string_tag_preserves_scalar_description() {
        let (metadata, body) = parse("---\ndescription: !!str true\n---\nbody").unwrap();
        assert_eq!(metadata.description, "true");
        assert_eq!(body, "body");
    }

    #[tokio::test]
    async fn listing_and_resolution_reject_the_same_invalid_winner() {
        let temp = tempfile::tempdir().unwrap();
        let paths = ConfigPaths {
            global: temp.path().join("config.toml"),
        };
        let root = temp.path().join("templates");
        fs::create_dir(&root).unwrap();
        let path = root.join("bad.md");
        let check = async || {
            let listed = list(&paths, None, &Cancellation::new())
                .await
                .unwrap_err()
                .to_string();
            let resolved = resolve(&paths, None, "bad", &[]).unwrap_err().to_string();
            assert_eq!(listed, resolved);
            assert!(listed.contains(path.to_str().unwrap()), "{listed}");
        };
        for bytes in [
            &b"---\ndescription: unclosed"[..],
            b"---\nargument-hint: [x]\n---\n",
            b"---\ndescription: true\n---\n",
            &[0xff],
            &vec![b'x'; MAX_BYTES + 1],
        ] {
            fs::write(&path, bytes).unwrap();
            check().await;
        }
        fs::remove_file(&path).unwrap();
        symlink("elsewhere", &path).unwrap();
        check().await;
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        check().await;
    }

    #[tokio::test]
    async fn listing_can_follow_global_config_parent_but_not_templates_directory() {
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("dotfiles");
        let root = real.join("templates");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("demo.md"), "---\ndescription: Demo\n---\n").unwrap();
        let link = temp.path().join("config");
        symlink(&real, &link).unwrap();
        let paths = ConfigPaths {
            global: link.join("config.toml"),
        };
        let cancel = Cancellation::new();
        assert_eq!(
            list(&paths, None, &cancel).await.unwrap()["demo"].description,
            "Demo"
        );
        fs::rename(&root, real.join("elsewhere")).unwrap();
        symlink("elsewhere", &root).unwrap();
        assert!(list(&paths, None, &cancel).await.is_err());
        cancel.cancel();
        assert!(matches!(
            list(&paths, None, &cancel).await,
            Err(Error::Interrupted)
        ));
    }

    #[test]
    fn removed_directory_name_is_not_searched() {
        let temp = tempfile::tempdir().unwrap();
        let paths = ConfigPaths {
            global: temp.path().join("global/config.toml"),
        };
        let removed = paths.global.with_file_name("prompts");
        fs::create_dir_all(&removed).unwrap();
        fs::write(removed.join("review.md"), "legacy").unwrap();

        let error = resolve(&paths, None, "review", &[]).unwrap_err();
        assert!(error.to_string().contains("templates/review.md"));
    }

    #[test]
    fn local_wins_and_only_absence_allows_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = Context::at(temp.path().join("project"));
        let paths = ConfigPaths {
            global: temp.path().join("global/config.toml"),
        };
        let global = paths.global.with_file_name("templates");
        let local = ctx.lm_dir.join("templates");
        fs::create_dir_all(&global).unwrap();
        fs::write(global.join("review.md"), "global").unwrap();
        fs::create_dir_all(&local).unwrap();
        let load = || resolve(&paths, Some(&ctx), "review", &[]);
        assert_eq!(load().unwrap().text, "global");
        let file = local.join("review.md");
        fs::write(
            &file,
            "---\ndescription: Review\n---\nReview the staged changes for ${1:-correctness}.\n",
        )
        .unwrap();
        assert_eq!(
            load().unwrap().text,
            "Review the staged changes for correctness.\n"
        );
        assert_eq!(
            resolve(&paths, Some(&ctx), "review", &["API stability"])
                .unwrap()
                .text,
            "Review the staged changes for API stability.\n"
        );
        fs::write(&file, [0xff]).unwrap();
        assert!(load().is_err());
        fs::remove_file(&file).unwrap();
        symlink(global.join("review.md"), &file).unwrap();
        assert!(load().is_err());
        fs::remove_dir_all(&local).unwrap();
        symlink(global, &local).unwrap();
        assert!(load().is_err());
        for bad in ["", "..", ".", "a/b", "review/", "../review", "/review"] {
            assert!(
                resolve(&paths, None, bad, &[])
                    .unwrap_err()
                    .to_string()
                    .contains("expected a template name")
            );
        }
    }
}
