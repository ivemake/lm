//! Resolve a named Markdown template into the ordinary user prompt.
use std::{collections::BTreeMap, fs::File, io::Read, path::Path, sync::LazyLock};

use lm_core::{Error, Result};
use regex::Regex;
use rustix::fs::{Mode, OFlags, open, openat};
use serde::de::IgnoredAny;

use crate::{config::ConfigPaths, context::Context};

const MAX_BYTES: usize = 4 * 1024 * 1024;

pub fn resolve(
    paths: &ConfigPaths,
    context: Option<&Context>,
    name: &str,
    args: &[String],
) -> Result<String> {
    if Path::new(name).file_name() != Some(name.as_ref()) {
        return Err(Error::Message(format!(
            "expected a template name, not a path: {name:?}"
        )));
    }
    let global = paths
        .global
        .parent()
        .ok_or_else(|| Error::Message("missing global config directory".into()))?;
    let filename = format!("{name}.md");
    let scopes = context
        .map(|c| (c.lm_dir.as_path(), true))
        .into_iter()
        .chain([(global, false)]);
    for (parent, project) in scopes {
        let path = parent.join("templates").join(&filename);
        let file = match open_template(parent, project, &filename) {
            Ok(file) => file,
            Err(rustix::io::Errno::NOENT) => continue,
            Err(e) => return Err(Error::io("open template", &path, e.into())),
        };
        if !file
            .metadata()
            .map_err(|e| Error::io("inspect", &path, e))?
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
            .map_err(|e| Error::io("read", &path, e))?;
        if text.len() > MAX_BYTES {
            return Err(Error::Message(format!(
                "template {} exceeds 4 MiB",
                path.display()
            )));
        }
        return body(&text)
            .and_then(|s| expand(s, args))
            .map_err(|e| Error::Message(format!("invalid template {}: {e}", path.display())));
    }
    Err(Error::Message(format!(
        "template {name:?} not found; expected templates/{filename} in the project or global lm configuration"
    )))
}

// Pin each directory before opening its child. As with skills, the global
// config parent can point at a dotfiles directory, but project data cannot.
fn open_template(parent: &Path, project: bool, filename: &str) -> rustix::io::Result<File> {
    let dir = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY;
    let parent = open(
        parent,
        if project { dir | OFlags::NOFOLLOW } else { dir },
        Mode::empty(),
    )?;
    let templates = openat(parent, "templates", dir | OFlags::NOFOLLOW, Mode::empty())?;
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    openat(templates, filename, flags, Mode::empty()).map(File::from)
}

fn body(text: &str) -> std::result::Result<&str, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some((opening, rest)) = text.split_once('\n') else {
        return Ok(text);
    };
    if opening.trim_end() != "---" {
        return Ok(text);
    }
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            let yaml = &rest[..offset];
            if !yaml.trim().is_empty() {
                serde_saphyr::from_str::<Option<BTreeMap<String, IgnoredAny>>>(yaml)
                    .map_err(|e| format!("invalid YAML frontmatter: {e}"))?;
            }
            return Ok(&rest[offset + line.len()..]);
        }
        offset += line.len();
    }
    Err("missing closing frontmatter delimiter".into())
}

fn expand(text: &str, args: &[String]) -> std::result::Result<String, String> {
    static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"\$\{(?<target>[0-9]+|ARGUMENTS|@):-(?<default>[^}]*)\}",
            r"|\$\{@:(?<start>[0-9]+)(?::(?<length>[0-9]+))?\}",
            r"|\$(?<simple>ARGUMENTS|@|[0-9]+)",
        ))
        .expect("valid Pi placeholder grammar")
    });
    let all = args.join(" ");
    let number = |s: &str| s.parse::<usize>().unwrap_or(usize::MAX);
    let value = |s: &str| match s {
        "@" | "ARGUMENTS" => &all,
        index => number(index)
            .checked_sub(1)
            .and_then(|i| args.get(i))
            .map_or("", String::as_str),
    };
    let mut output = String::new();
    let mut end = 0;
    for token in TOKENS.captures_iter(text) {
        let span = token.get(0).unwrap();
        output.push_str(&text[end..span.start()]);
        if let Some(target) = token.name("target") {
            let arg = value(target.as_str());
            output.push_str(if arg.is_empty() {
                &token["default"]
            } else {
                arg
            });
        } else if let Some(start) = token.name("start") {
            let start = number(start.as_str()).saturating_sub(1).min(args.len());
            let length = token
                .name("length")
                .map_or(usize::MAX, |n| number(n.as_str()));
            let stop = start.saturating_add(length).min(args.len());
            output.push_str(&args[start..stop].join(" "));
        } else {
            output.push_str(value(&token["simple"]));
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
    Ok(output)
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
        ]
        .map(str::to_owned);
        let text =
            "$1 [$2] $10 <$11> ${2:-fallback} ${3:-$1} ${@:2:2}|${@:9}|${@:20}|${@:1:0} $HOME\n";
        assert_eq!(
            expand(text, &args).unwrap(),
            "API stability [$1] ten <> $1 $1 $1 |9 ten|| $HOME\n"
        );
        for token in [
            "$@",
            "$ARGUMENTS",
            "${@:-none}",
            "${ARGUMENTS:-none}",
            "${@:0}",
        ] {
            assert_eq!(expand(token, &args).unwrap(), args.join(" "));
        }
        assert_eq!(
            expand("$1|$@|${1:-correctness}|${@:-all}", &[]).unwrap(),
            "||correctness|all"
        );
    }

    #[test]
    fn strips_only_initial_metadata() {
        let markdown = "\r\nReview $1.\r\n---\r\n";
        let header = "---\r\ndescription: Review changes\r\nargument-hint: '[focus]'\r\n---\r\n";
        assert_eq!(body(&format!("{header}{markdown}")).unwrap(), markdown);
        assert_eq!(body(markdown).unwrap(), markdown);
        assert_eq!(body("\u{feff}---\n---\nbody").unwrap(), "body");
        assert!(body("---\ndescription: [\n---\n").is_err());
        assert!(body("---\ndescription: Unclosed").is_err());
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
        assert_eq!(load().unwrap(), "global");
        let file = local.join("review.md");
        fs::write(
            &file,
            "---\ndescription: Review\n---\nReview the staged changes for ${1:-correctness}.\n",
        )
        .unwrap();
        assert_eq!(
            load().unwrap(),
            "Review the staged changes for correctness.\n"
        );
        assert_eq!(
            resolve(&paths, Some(&ctx), "review", &["API stability".into()]).unwrap(),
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
