---
name: verify-lm
description: Verify changes to the lm Rust workspace with consistent format, diff, test, Clippy, and real-microVM checks. Use when implementing or reviewing changes that need verification.
---

Choose the smallest check that verifies the change. Respect requests not to run tests or instructions to use existing test evidence.

Run the bundled script with `sh`, using an absolute path so it works from any invocation directory:

```sh
sh /skills/verify-lm/scripts/verify.sh quick /workspace lm-terminal
```

- `quick ROOT [PACKAGE [FILTER]]` checks formatting and whitespace in staged and unstaged diffs. Supply the affected Cargo package, and optionally a test-name filter, for code changes. Omit the package for a static-only check, such as a documentation change.
- `full ROOT` also runs locked workspace tests and Clippy on all targets. Use it for cross-crate changes or when a full check is requested. It does not run the ignored real-microVM tests.
- `vm ROOT` runs the ignored real-microVM suite. Use a virtualization-capable runner with `LM_FORWARD_TEST_IMAGE` set to the forwarding test image described in the README. Use this for guarantees mocks cannot verify, such as mount permissions. An unavailable runner means **not verified**, not passed.

If available, use the runner's provisioned writable `CARGO_TARGET_DIR`. Otherwise the script uses a directory under the user's cache. The skill does not install dependencies, change Git trust settings, or grant access to hardware. Cold package builds in the microVM can take 5–10 minutes. Set the tool timeout to at least 1200 seconds for checks that compile Rust. If a prerequisite is missing, report it rather than repeatedly retrying. In the final answer, name what passed, failed, or was not run.
