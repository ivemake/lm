//! The host-side editor owns the terminal only during prompt preparation.
use std::{
    fmt::Write as _,
    fs::{self, OpenOptions},
    io::Write as _,
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use lm_core::{Cancellation, Error, ReasoningEffort, Result};
use lm_state::{
    config::{ModelSelection, NetworkMode},
    frontmatter::split_at_closing_delimiter,
    templates::Expansion,
};
use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, raise, sigaction};
use rustix::fs::{Mode, OFlags, open};
use serde::Deserialize;

mod editor;

use crate::cli::PromptOptions;

const COMMENT: &str = "# Optional settings: template, model, effort, network, write, to-host, to-guest, mounts, secrets.";

fn render(options: &PromptOptions, body: &str) -> String {
    let mut out = format!("---\n{COMMENT}\n");
    if let Some(model) = &options.model {
        writeln!(out, "model: {}", serde_json::json!(model.to_string())).unwrap();
    }
    if let Some(effort) = options.effort {
        writeln!(out, "effort: {}", effort.as_str()).unwrap();
    }
    if let Some(network) = options.sandbox.network {
        writeln!(out, "network: {}", network.as_str()).unwrap();
    }
    if options.sandbox.allow_writes {
        out.push_str("write: true\n");
    }
    fn mapping(listener: u16, destination: u16) -> String {
        if listener == destination {
            listener.to_string()
        } else {
            format!("\"{listener}:{destination}\"")
        }
    }
    if !options.sandbox.ports.is_empty() {
        let ports: Vec<_> = options
            .sandbox
            .ports
            .iter()
            .map(|p| mapping(p.host, p.guest))
            .collect();
        writeln!(out, "to-host: [{}]", ports.join(", ")).unwrap();
    }
    if !options.sandbox.remote_ports.is_empty() {
        let ports: Vec<_> = options
            .sandbox
            .remote_ports
            .iter()
            .map(|p| mapping(p.guest, p.host))
            .collect();
        writeln!(out, "to-guest: [{}]", ports.join(", ")).unwrap();
    }
    if !options.sandbox.secrets.is_empty() {
        writeln!(
            out,
            "secrets: {}",
            serde_json::json!(options.sandbox.secrets)
        )
        .unwrap();
    }
    if !options.sandbox.mounts.is_empty() {
        let values = options
            .sandbox
            .mounts
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        writeln!(out, "mounts: {}", serde_json::json!(values)).unwrap();
    }
    out.push_str("---\n");
    out.push_str(body);
    out
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
struct Settings {
    template: Option<String>,
    model: Option<ModelSelection>,
    effort: Option<ReasoningEffort>,
    network: Option<NetworkMode>,
    write: bool,
    to_host: Vec<String>,
    to_guest: Vec<String>,
    mounts: Vec<String>,
    secrets: Vec<String>,
}

fn parse(text: &str) -> Result<(Settings, &str)> {
    let content = text.strip_prefix('\u{feff}').unwrap_or(text);
    let (first, rest) = content.split_once('\n').unwrap_or((content, ""));
    if first.trim_end() != "---" {
        return Ok((Settings::default(), text));
    }
    let (yaml, body) = split_at_closing_delimiter(rest)
        .ok_or_else(|| Error::Message("missing closing --- in prompt settings".into()))?;
    let options = serde_saphyr::options! { strict_booleans: true };
    let settings = serde_saphyr::from_str_with_options::<Option<Settings>>(yaml, options)
        .map_err(|e| Error::Message(format!("invalid prompt settings: {e}")))?;
    Ok((settings.unwrap_or_default(), body))
}

fn finish(
    text: &str,
    attachment_only: bool,
    options: &mut PromptOptions,
    resolve: impl FnOnce(&str, &[&str]) -> Result<Expansion>,
) -> Result<String> {
    let (settings, body) = parse(text)?;
    let body = match settings.template.as_deref() {
        Some(name) => {
            let arg = (!body.trim().is_empty()).then_some(body);
            let expanded = resolve(name, arg.as_slice())?;
            if arg.is_some() && !expanded.used_first_arg {
                return Err(Error::Message(format!(
                    "template {name:?} does not use the draft body; clear the body to run the template alone, or remove template: to use your text"
                )));
            }
            expanded.text
        }
        None => body.to_owned(),
    };
    if body.trim().is_empty() && (!attachment_only || text.trim().is_empty()) {
        return Err(Error::Message("empty prompt; cancelled".into()));
    }
    options.sandbox.allow_writes = settings.write;
    options.model = settings.model;
    options.effort = settings.effort;
    options.sandbox.network = settings.network;
    options.sandbox.remote_ports = settings
        .to_guest
        .iter()
        .map(|p| p.parse())
        .collect::<std::result::Result<_, String>>()
        .map_err(Error::Message)?;
    options.sandbox.ports = settings
        .to_host
        .iter()
        .map(|p| p.parse())
        .collect::<std::result::Result<_, String>>()
        .map_err(Error::Message)?;
    options.sandbox.secrets = settings.secrets;
    options.sandbox.mounts = settings
        .mounts
        .iter()
        .map(|m| m.parse())
        .collect::<std::result::Result<_, String>>()
        .map_err(Error::Message)?;
    Ok(body)
}

// Tokio keeps process-wide handlers installed even after their receivers drop.
// Route HUP/TERM to the invocation's SIGINT listener only while we own a draft.
struct DraftSignal(Signal, SigAction);

impl DraftSignal {
    fn install(signal: Signal) -> Result<Self> {
        extern "C" fn interrupt(_: i32) {
            // Even a launcher that masks SIGINT must still be able to terminate
            // us with SIGTERM. Signal return restores this thread's old mask.
            let errno = nix::errno::Errno::last_raw();
            let mut mask = SigSet::empty();
            mask.add(Signal::SIGINT);
            let _ = mask.thread_unblock();
            let _ = raise(Signal::SIGINT);
            nix::errno::Errno::set_raw(errno);
        }
        let action = SigAction::new(
            SigHandler::Handler(interrupt),
            SaFlags::SA_RESTART,
            SigSet::empty(),
        );
        // SAFETY: the handler uses only async-signal-safe POSIX operations.
        let old = unsafe { sigaction(signal, &action) }
            .map_err(|e| Error::Message(format!("listen for {signal}: {e}")))?;
        Ok(Self(signal, old))
    }
}

impl Drop for DraftSignal {
    fn drop(&mut self) {
        // SAFETY: restore the disposition saved for this signal by install().
        let _ = unsafe { sigaction(self.0, &self.1) };
    }
}

pub async fn prompt(
    options: &mut PromptOptions,
    body: &str,
    fork_edit: bool,
    workspace: &Path,
    cancellation: &Cancellation,
    resolve: impl FnOnce(&str, &[&str]) -> Result<Expansion>,
) -> Result<String> {
    let tty = OpenOptions::new().read(true).write(true).open("/dev/tty")
        .map_err(|_| Error::Message("prompt editing requires a controlling terminal; pass a prompt to run directly or use `lm history` for status".into()))?;
    let _hangup = DraftSignal::install(Signal::SIGHUP)?;
    let _terminate = DraftSignal::install(Signal::SIGTERM)?;
    let dir = lm_state::tempdir::outside_workspace(&std::env::temp_dir(), workspace, "lm-prompt-")?;
    let path = dir.path().join("prompt.md");
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .and_then(|mut file| file.write_all(render(options, body).as_bytes()))
        .map_err(|e| Error::io("write", &path, e))?;
    editor::edit(&path, &tty, cancellation).await?;
    let attachment_only = fork_edit && body.trim().is_empty() && !options.attachments.is_empty();
    read_draft(&path, options, attachment_only, cancellation, resolve)
}

fn read_draft(
    path: &Path,
    options: &mut PromptOptions,
    attachment_only: bool,
    cancellation: &Cancellation,
    resolve: impl FnOnce(&str, &[&str]) -> Result<Expansion>,
) -> Result<String> {
    // Editors can replace the file. Check the opened file, not the name;
    // a FIFO must not block open before we can inspect it.
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = fs::File::from(
        open(path, flags, Mode::empty()).map_err(|e| Error::io("open", path, e.into()))?,
    );
    if !file
        .metadata()
        .map_err(|e| Error::io("inspect", path, e))?
        .is_file()
    {
        return Err(Error::Message("saved draft is not a regular file".into()));
    }
    let saved = std::io::read_to_string(file).map_err(|e| Error::io("read", path, e))?;
    let prompt = finish(&saved, attachment_only, options, resolve);
    if cancellation.is_cancelled() {
        Err(Error::Interrupted)
    } else {
        prompt
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use clap::Parser;

    fn options(args: &[&str]) -> PromptOptions {
        Cli::try_parse_from(args).unwrap().options
    }

    fn no_lookup(_: &str, _: &[&str]) -> Result<Expansion> {
        panic!("the draft body should not trigger template expansion")
    }

    #[test]
    fn cancellation_during_saved_draft_expansion_stops_the_handoff() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("prompt.md");
        fs::write(&path, "---\ntemplate: plan\n---\nsaved").unwrap();
        let token = Cancellation::new();
        let result = read_draft(&path, &mut options(&["lm"]), false, &token, |_, args| {
            assert_eq!(args, ["saved"]);
            token.cancel();
            Ok(Expansion {
                text: "ready to send".into(),
                used_first_arg: true,
            })
        });
        assert!(matches!(result, Err(Error::Interrupted)));
    }

    #[test]
    fn editor_replaces_and_removes_secret_grants() {
        let mut opts = options(&["lm", "--secret", "B", "--secret", "A"]);
        let draft = render(&opts, "body");
        assert_eq!(parse(&draft).unwrap().0.secrets, ["B", "A"]);
        finish(
            "---\nsecrets:\n  - C\n---\nbody",
            false,
            &mut opts,
            no_lookup,
        )
        .unwrap();
        assert_eq!(opts.sandbox.secrets, ["C"]);
        finish("---\nwrite: true\n---\nbody", false, &mut opts, no_lookup).unwrap();
        assert!(opts.sandbox.secrets.is_empty());
    }

    #[test]
    fn mount_settings_round_trip_and_replace_the_cli_list() {
        let mut opts = options(&[
            "lm",
            "-v",
            "./notes #1:/input a",
            "--mount",
            "out:/output:rw",
        ]);
        let draft = render(&opts, "do work");
        let (settings, _) = parse(&draft).unwrap();
        assert_eq!(
            settings.mounts,
            ["./notes #1:/input a:ro", "out:/output:rw"]
        );
        let old = opts.sandbox.mounts.clone();
        assert_eq!(
            finish(&draft, false, &mut opts, no_lookup).unwrap(),
            "do work"
        );
        assert_eq!(opts.sandbox.mounts, old);
        let edited = "---\nmounts: [\"somewhere:/else\"]\n---\nnew body";
        assert_eq!(
            finish(edited, false, &mut opts, no_lookup).unwrap(),
            "new body"
        );
        assert_eq!(opts.sandbox.mounts, ["somewhere:/else:ro".parse().unwrap()]);
        assert!(finish("---\nmounts: [bad]\n---\nbody", false, &mut opts, no_lookup).is_err());
        finish("no settings", false, &mut opts, no_lookup).unwrap();
        assert!(opts.sandbox.mounts.is_empty());
    }

    #[test]
    fn omitted_options_stay_omitted_and_body_is_literal() {
        let mut opts = options(&["lm"]);
        let body = "# A heading\n\n---\nwrite: true\n---\n    $1 \n";
        let draft = render(&opts, body);
        assert_eq!(draft, format!("---\n{COMMENT}\n---\n{body}"));
        assert_eq!(finish(&draft, false, &mut opts, no_lookup).unwrap(), body);
        assert!(!opts.sandbox.allow_writes);
    }

    #[test]
    fn edited_settings_replace_flags_but_leave_cli_only_options_alone() {
        let mut opts = options(&[
            "lm",
            "--btw",
            "-a",
            "one.pdf",
            "-w",
            "-e",
            "high",
            "-m",
            "openai/id: #test",
            "-L8080:3000",
            "-R5432",
        ]);
        let draft = render(&opts, "expanded");
        let (settings, _) = parse(&draft).unwrap();
        assert!(settings.template.is_none());
        assert_eq!(settings.model, opts.model);
        assert_eq!(settings.effort, opts.effort);
        assert!(settings.write);
        assert_eq!(settings.to_host, ["8080:3000"]);
        assert_eq!(settings.to_guest, ["5432"]);

        let edited =
            "---\r\nto-guest: [\"15432:5432\"]\r\nto-host: [3000]\r\n---\r\n  Edited $1\r\n";
        assert_eq!(
            finish(edited, false, &mut opts, no_lookup).unwrap(),
            "  Edited $1\r\n"
        );
        assert!(!opts.sandbox.allow_writes && opts.effort.is_none() && opts.model.is_none());
        assert!(opts.btw && opts.attachments == [std::path::PathBuf::from("one.pdf")]);
        assert_eq!(opts.sandbox.remote_ports, ["15432:5432".parse().unwrap()]);
        assert_eq!(opts.sandbox.ports, ["3000".parse().unwrap()]);
    }

    #[test]
    fn selected_template_uses_the_body_verbatim_or_defaults_when_blank() {
        let mut opts = options(&["lm", "-a", "one.pdf"]);
        let temp = tempfile::tempdir().unwrap();
        let paths = lm_state::config::ConfigPaths {
            global: temp.path().join("config.toml"),
        };
        let dir = temp.path().join("templates");
        fs::create_dir(&dir).unwrap();
        let plan = dir.join("plan.md");
        let mut submit = |body: &str| {
            finish(
                &format!("---\ntemplate: plan\n---\n{body}"),
                false,
                &mut opts,
                |name, args| lm_state::templates::resolve(&paths, None, name, args),
            )
        };
        fs::write(&plan, "[${1:-default}][$2]").unwrap();
        let body = "  'API stability'\r\nkeep $1 and $@  \r\n";
        assert_eq!(submit(body).unwrap(), format!("[{body}][]"));
        assert_eq!(submit(" \r\n").unwrap(), "[default][]");

        fs::write(&plan, "Only $2").unwrap();
        let error = submit(body).unwrap_err().to_string();
        assert!(
            error.contains("template \"plan\" does not use the draft body"),
            "{error}"
        );
        fs::write(&plan, "$1").unwrap();
        assert!(submit("").unwrap_err().to_string().contains("empty prompt"));
        assert!(finish("\n", false, &mut opts, no_lookup).is_err());
    }

    #[test]
    fn network_overrides_round_trip_and_can_be_removed() {
        for mode in NetworkMode::ALL {
            let mut opts = options(&["lm", "--network", mode.as_str()]);
            let draft = render(&opts, "body");
            assert_eq!(parse(&draft).unwrap().0.network, Some(mode));
            finish("body", false, &mut opts, no_lookup).unwrap();
            assert_eq!(opts.sandbox.network, None);
            finish(&draft, false, &mut opts, no_lookup).unwrap();
            assert_eq!(opts.sandbox.network, Some(mode));
        }
        assert!(parse("---\nnetwork: all\n---\nbody").is_err());
    }

    #[test]
    fn supported_efforts_round_trip_without_confusing_none_with_omission() {
        assert_eq!(parse("body").unwrap().0.effort, None);
        assert_eq!(
            parse("---\neffort: null\n---\nbody").unwrap().0.effort,
            None
        );
        for effort in ReasoningEffort::ALL {
            let opts = options(&["lm", "--effort", effort.as_str()]);
            let draft = render(&opts, "body");
            let (settings, body) = parse(&draft).unwrap();
            assert_eq!(settings.effort, Some(effort));
            assert_eq!(body, "body");
        }
    }

    #[test]
    fn invalid_headers_are_not_sent_as_prompt_text() {
        for header in [
            "---",
            "---\nwrite: true\n",
            "---\nwrite: yes\n---",
            "---\nwrite: 'true'\n---",
            "---\nattach: []\n---",
            "---\nwrite: [\n---",
            "---\nmodel: invalid\n---",
            "---\neffort: extreme\n---",
            "---\nto-host: [0]\n---",
            "---\nto-guest: ['1:']\n---",
        ] {
            assert!(
                finish(
                    &format!("{header}\ntext"),
                    false,
                    &mut options(&["lm"]),
                    no_lookup
                )
                .is_err(),
                "{header}"
            );
        }
    }
}
