//! The session log is authoritative. A record is framed by its terminating LF;
//! only an incomplete frame at EOF can be discarded during recovery.
use std::{
    collections::{HashMap, VecDeque},
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{
    AttachmentRef, Session, SessionWriteGuard, attachment_format, now, persisted_format_error,
    session_history, timestamp,
};
use crate::history::Message;
use lm_core::{Error, Result};

const VERSION: u32 = 8;
const COMPACTION_VERSION: u32 = 1;

/// A message in an immutable WAL frame. Prompts, summaries and settlement
/// notes occupy slot zero of their respective frames.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Boundary {
    seq: u64,
    index: usize,
}

#[derive(Debug, Deserialize, Serialize)]
struct Header {
    #[serde(rename = "type")]
    kind: String,
    version: u32,
    id: String,
    created_at: String,
}

#[derive(Debug, Deserialize, Serialize)]
struct Record {
    seq: u64,
    invocation: usize,
    at: String,
    #[serde(flatten)]
    event: Event,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    InvocationStarted {
        prompt: String,
        provider: String,
        model: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<AttachmentRef>,
    },
    /// A closed transcript suffix. The frame commits all its messages together.
    Checkpoint {
        #[serde(deserialize_with = "crate::history::deserialize_messages")]
        messages: Vec<Message>,
    },
    /// Replaces a prefix of this invocation's input plus committed exchanges.
    /// The inclusive boundary is authoritative. Check the cached length on replay.
    Compaction {
        version: u32,
        through: Boundary,
        prefix_len: usize,
        summary: String,
    },
    ToolIntent {
        dispatch_id: u64,
        step: usize,
        call_id: String,
        name: String,
        args: serde_json::Value,
    },
    ToolOutcome {
        dispatch_id: u64,
        outcome: ToolOutcome,
    },
    InvocationEnded {
        #[serde(flatten)]
        status: InvocationEnd,
    },
}

impl Event {
    fn attachments(&self) -> &[AttachmentRef] {
        match self {
            Self::InvocationStarted { attachments, .. } => attachments,
            _ => &[],
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcome {
    Success,
    Failure,
    Denied,
    Skipped,
}

impl ToolOutcome {
    pub fn label(self) -> &'static str {
        match self {
            Self::Success => "succeeded",
            Self::Failure => "failed",
            Self::Denied => "denied",
            Self::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum InvocationEnd {
    Completed {
        response: String,
    },
    Failed {
        category: FailureCategory,
        /// Number of complete checkpoints included in the last input
        /// that produced a usable model response.
        #[serde(default)]
        accepted_checkpoints: usize,
    },
    Interrupted,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureCategory {
    Selection,
    Sandbox,
    ModelOrAgent,
}

impl FailureCategory {
    pub fn label(self) -> &'static str {
        match self {
            Self::Selection => "session selection",
            Self::Sandbox => "sandbox",
            Self::ModelOrAgent => "model or agent",
        }
    }
}

#[derive(Debug)]
pub struct Invocation {
    pub id: usize,
    pub prompt: String,
    pub provider: String,
    pub model: String,
    pub attachments: Vec<AttachmentRef>,
    pub events: Vec<Event>,
    /// A valid log may end without a settlement. Once we hold a session lock,
    /// no writer is still running, so readers project that case as interrupted.
    pub end: Option<InvocationEnd>,
}

impl Invocation {
    pub fn response(&self) -> Option<&str> {
        match &self.end {
            Some(InvocationEnd::Completed { response }) => Some(response),
            _ => None,
        }
    }

    pub fn tools(&self) -> impl DoubleEndedIterator<Item = (&str, Option<ToolOutcome>)> {
        let outcomes: HashMap<_, _> = self
            .events
            .iter()
            .filter_map(|event| match event {
                Event::ToolOutcome {
                    dispatch_id,
                    outcome,
                } => Some((dispatch_id, *outcome)),
                _ => None,
            })
            .collect();
        self.events.iter().filter_map(move |event| match event {
            Event::ToolIntent {
                dispatch_id, name, ..
            } => Some((name.as_str(), outcomes.get(dispatch_id).copied())),
            _ => None,
        })
    }

    pub fn status(&self) -> String {
        let mut status = match self.end {
            Some(InvocationEnd::Completed { .. }) => return "completed".into(),
            Some(InvocationEnd::Failed { category, .. }) => {
                format!("failed ({})", category.label())
            }
            Some(InvocationEnd::Interrupted) | None => "interrupted".into(),
        };
        let mut counts = [0; 5];
        for (_, outcome) in self.tools() {
            counts[match outcome {
                Some(ToolOutcome::Success) => 0,
                Some(ToolOutcome::Failure) => 1,
                Some(ToolOutcome::Denied) => 2,
                Some(ToolOutcome::Skipped) => 3,
                None => 4,
            }] += 1;
        }
        for (count, label) in counts.into_iter().zip([
            "succeeded",
            "failed",
            "denied",
            "skipped",
            "with unknown outcome",
        ]) {
            if count > 0 {
                let plural = if count == 1 { "" } else { "s" };
                status.push_str(&format!("; {count} tool{plural} {label}"));
            }
        }
        status
    }
}

#[derive(Debug)]
pub struct SessionLog {
    pub id: String,
    pub created_at: String,
    pub invocations: Vec<Invocation>,
}

// The same transition checker gates appends and replay. It keeps only the
// effective message addresses and the last assistant for adjacency checks.
struct Replay {
    updated_at: DateTime<Utc>,
    next_seq: u64,
    next_invocation: usize,
    active: Option<usize>,
    checkpoint_ends: Vec<usize>,
    last_assistant: Option<Message>,
    // Keep the original input coordinates until settlement, just like Rig.
    context: Vec<Option<Boundary>>,
    prompt: usize,
    compacted: Option<(usize, Boundary)>,
    tools: HashMap<u64, bool>,
}

/// A progress summary follows the prompt that was excluded from its input.
pub(super) fn project<T>(context: &mut Vec<T>, prompt: usize, end: usize, summary: T) {
    let pinned = (end > prompt).then(|| context.remove(prompt));
    context.splice(
        ..end - usize::from(pinned.is_some()),
        pinned.into_iter().chain([summary]),
    );
}

impl Replay {
    fn new(created_at: DateTime<Utc>) -> Self {
        Self {
            updated_at: created_at,
            next_seq: 1,
            next_invocation: 1,
            active: None,
            checkpoint_ends: Vec::new(),
            last_assistant: None,
            context: Vec::new(),
            prompt: 0,
            compacted: None,
            tools: HashMap::new(),
        }
    }

    fn boundary(&self, len: usize) -> Option<Boundary> {
        self.context.get(len.checked_sub(1)?).copied().flatten()
    }

    fn apply(&mut self, record: &Record, at: DateTime<Utc>) -> std::result::Result<(), String> {
        if record.seq != self.next_seq {
            return Err("nonconsecutive sequence number".into());
        }
        if let Event::InvocationStarted { .. } = record.event {
            if self.active.is_some() || record.invocation != self.next_invocation {
                return Err("unexpected invocation start".into());
            }
            self.prompt = self.context.len();
            self.context.push(Some(Boundary {
                seq: record.seq,
                index: 0,
            }));
            self.active = Some(record.invocation);
            self.next_invocation += 1;
        } else {
            if self.active != Some(record.invocation) {
                return Err("event has no matching open invocation".into());
            }
            match &record.event {
                Event::Checkpoint { messages } => {
                    if messages.is_empty() {
                        return Err("empty transcript checkpoint".into());
                    }
                    let paired: Vec<_> = self.last_assistant.iter().chain(messages).collect();
                    rig::conversation::pairing::validate(&paired)
                        .map_err(|error| error.to_string())?;
                    self.last_assistant = messages
                        .last()
                        .filter(|m| matches!(m, Message::Assistant(_)))
                        .cloned();
                    let start = self.context.len();
                    self.context.extend((0..messages.len()).map(|index| {
                        Some(Boundary {
                            seq: record.seq,
                            index,
                        })
                    }));
                    for (index, safe) in crate::history::suffix_starts(messages.iter()) {
                        if !safe && index > 0 {
                            self.context[start + index - 1] = None;
                        }
                    }
                    self.checkpoint_ends.push(self.context.len());
                }
                Event::Compaction {
                    version,
                    through,
                    prefix_len,
                    summary,
                } => {
                    if *version != COMPACTION_VERSION || summary.trim().is_empty() {
                        return Err("invalid compaction version or summary".into());
                    }
                    if self.boundary(*prefix_len) != Some(*through)
                        || *prefix_len == self.prompt + 1
                        || self
                            .compacted
                            .is_some_and(|(previous, _)| *prefix_len <= previous)
                    {
                        return Err("invalid compaction boundary".into());
                    }
                    self.compacted = Some((
                        *prefix_len,
                        Boundary {
                            seq: record.seq,
                            index: 0,
                        },
                    ));
                }
                Event::ToolIntent { dispatch_id, .. } => {
                    if self.tools.insert(*dispatch_id, false).is_some() {
                        return Err("duplicate tool intent".into());
                    }
                }
                Event::ToolOutcome { dispatch_id, .. } => {
                    let pending = self
                        .tools
                        .get_mut(dispatch_id)
                        .filter(|done| !**done)
                        .ok_or("tool outcome has no matching pending intent")?;
                    *pending = true;
                }
                Event::InvocationEnded { status } => {
                    if matches!(status, InvocationEnd::Completed { .. })
                        && self.tools.values().any(|done| !done)
                    {
                        return Err("successful invocation has a tool with unknown outcome".into());
                    }
                    if let InvocationEnd::Failed {
                        accepted_checkpoints,
                        ..
                    } = status
                        && *accepted_checkpoints > self.checkpoint_ends.len()
                    {
                        return Err("accepted checkpoint count exceeds committed history".into());
                    }
                    self.active = None;
                    self.last_assistant = None;
                    if let InvocationEnd::Failed {
                        accepted_checkpoints,
                        ..
                    } = status
                    {
                        let keep = accepted_checkpoints
                            .checked_sub(1)
                            .map_or(self.prompt, |i| self.checkpoint_ends[i]);
                        self.context.truncate(keep);
                    }
                    if let Some((end, summary)) = self.compacted.take() {
                        if end > self.context.len() {
                            return Err("compaction covers rejected history".into());
                        }
                        project(&mut self.context, self.prompt, end, Some(summary));
                    }
                    if !matches!(status, InvocationEnd::Completed { .. }) {
                        self.context.push(Some(Boundary {
                            seq: record.seq,
                            index: 0,
                        }));
                    }
                    self.checkpoint_ends.clear();
                    self.tools.clear();
                }
                Event::InvocationStarted { .. } => unreachable!("handled above"),
            }
        }
        self.updated_at = at;
        self.next_seq += 1;
        Ok(())
    }
}

fn invalid(path: &Path, message: impl Into<String>) -> Error {
    Error::InvalidSession {
        path: path.into(),
        message: message.into(),
    }
}

fn open(session: &Session, append: bool) -> Result<File> {
    let path = &session.log_path;
    let file = OpenOptions::new()
        .read(true)
        .append(append)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| Error::io("open", path, e))?;
    if !file
        .metadata()
        .map_err(|e| Error::io("inspect", path, e))?
        .is_file()
    {
        return Err(invalid(path, "expected a regular file"));
    }
    Ok(file)
}

pub(super) fn check_log_header(session: &Session, append: bool) -> Result<()> {
    let mut reader = BufReader::new(open(session, append)?);
    read_header(&mut reader, session, &mut Vec::new())
        .map(|_| ())
        .map_err(persisted_format_error)
}

fn read_frame(reader: &mut impl BufRead, path: &Path, line: &mut Vec<u8>) -> Result<usize> {
    line.clear();
    reader
        .read_until(b'\n', line)
        .map_err(|e| Error::io("read", path, e))
}

fn read_header(
    reader: &mut impl BufRead,
    session: &Session,
    line: &mut Vec<u8>,
) -> Result<(Header, DateTime<Utc>)> {
    let path = &session.log_path;
    read_frame(reader, path, line)?;
    if !line.ends_with(b"\n") {
        return Err(invalid(path, "missing complete session header"));
    }
    // A derived struct also accepts a positional array. The wire header is
    // specifically an object with a string discriminator.
    if line.trim_ascii_start().first() != Some(&b'{') {
        return Err(invalid(path, "header: expected a JSON object"));
    }
    let header: Header =
        serde_json::from_slice(line).map_err(|e| invalid(path, format!("header: {e}")))?;
    if header.kind != "session" {
        return Err(invalid(path, "header: expected type \"session\""));
    }
    if header.id != session.id {
        return Err(invalid(
            path,
            format!(
                "header ID {:?} does not match directory {:?}",
                header.id, session.id
            ),
        ));
    }
    let created_at = timestamp(&header.created_at, path)?;
    if header.version != VERSION {
        return Err(invalid(path, "unexpected header version"));
    }
    Ok((header, created_at))
}

struct Scan {
    header: Header,
    created_at: DateTime<Utc>,
    replay: Replay,
    valid_len: u64,
    torn_tail: bool,
}

fn scan(file: &File, session: &Session, mut visit: impl FnMut(Record)) -> Result<Scan> {
    let path = &session.log_path;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let (header, created_at) = read_header(&mut reader, session, &mut line)?;
    let mut valid_len = line.len() as u64;
    let mut replay = Replay::new(created_at);
    let torn_tail = loop {
        let bytes = read_frame(&mut reader, path, &mut line)?;
        if bytes == 0 {
            break false;
        }
        if !line.ends_with(b"\n") {
            break true;
        }
        let line_number = replay.next_seq + 1;
        let record = serde_json::from_slice::<Record>(&line).map_err(|error| {
            let invocation = replay.active.unwrap_or(replay.next_invocation);
            invalid(
                path,
                format!("line {line_number}: invocation {invocation}: {error}"),
            )
        })?;
        let at = timestamp(&record.at, path)?;
        replay
            .apply(&record, at)
            .map_err(|error| invalid(path, format!("line {line_number}: {error}")))?;
        for reference in record.event.attachments() {
            attachment_format(session, reference)?;
        }
        visit(record);
        valid_len += bytes as u64;
    };
    Ok(Scan {
        header,
        created_at,
        replay,
        valid_len,
        torn_tail,
    })
}

fn read_log(file: &File, session: &Session) -> Result<(Scan, Vec<Invocation>)> {
    let mut invocations: Vec<Invocation> = Vec::new();
    let scan = scan(file, session, |record| match record.event {
        Event::InvocationStarted {
            prompt,
            provider,
            model,
            attachments,
        } => {
            invocations.push(Invocation {
                id: record.invocation,
                prompt,
                provider,
                model,
                attachments,
                events: Vec::new(),
                end: None,
            });
        }
        event => {
            let invocation = invocations.last_mut().expect("validated invocation start");
            match event {
                Event::InvocationEnded { status } => invocation.end = Some(status),
                event => invocation.events.push(event),
            }
        }
    })
    .map_err(persisted_format_error)?;
    Ok((scan, invocations))
}

pub(super) fn load(session: &Session) -> Result<SessionLog> {
    let (scan, invocations) = read_log(&open(session, false)?, session)?;
    Ok(SessionLog {
        id: scan.header.id,
        created_at: scan.header.created_at,
        invocations,
    })
}

pub(super) fn summary(session: &Session) -> Result<super::SessionSummary> {
    let mut first_prompt = None;
    let scan = scan(&open(session, false)?, session, |record| {
        if let Event::InvocationStarted { prompt, .. } = record.event {
            first_prompt.get_or_insert(prompt);
        }
    })
    .map_err(persisted_format_error)?;
    Ok(super::SessionSummary {
        id: scan.header.id,
        created_at: scan.created_at,
        updated_at: scan.replay.updated_at,
        first_prompt,
    })
}

/// A validated snapshot, independent of the source lock.
#[derive(Default)]
pub struct Fork(Vec<Record>);

pub struct Draft {
    pub prompt: String,
    pub attachments: Vec<super::PreparedAttachment>,
    pub paths: Vec<std::path::PathBuf>,
}

/// Resolve a one-based turn or a negative offset from the latest turn.
pub fn resolve_turn(count: usize, n: isize) -> Result<usize> {
    let index = if n < 0 {
        count.checked_add_signed(n)
    } else {
        Some(n as usize)
    };
    index.filter(|i| (1..=count).contains(i)).ok_or_else(|| {
        Error::Message(format!(
            "turn {n} not found in session (available turns: 1..={count})"
        ))
    })
}

pub(super) fn bounds(
    count: usize,
    from: Option<isize>,
    turn: Option<isize>,
) -> Result<(usize, usize)> {
    if count == 0 {
        return Err(Error::Message("session has no invocations".into()));
    }
    let resolve = |n| resolve_turn(count, n);
    let first = from.map(resolve).transpose()?.unwrap_or(1);
    let last = turn.map(resolve).transpose()?.unwrap_or(count);
    if first > last {
        return Err(Error::Message(format!(
            "start turn {first} follows end turn {last}"
        )));
    }
    Ok((first, last))
}

impl super::SessionReadGuard {
    pub fn fork(
        &self,
        from: Option<isize>,
        turn: Option<isize>,
        edit: bool,
    ) -> Result<(Fork, Option<Draft>)> {
        let session = &self.0.session;
        let mut records = VecDeque::<Record>::new();
        let scan = scan(&open(session, false)?, session, |record| {
            // Validate the entire log, but keep only possible members of the range.
            if let Some(start) = from.filter(|n| *n < 0) {
                let earliest = record.invocation.saturating_sub(start.unsigned_abs());
                while records.front().is_some_and(|r| r.invocation < earliest) {
                    records.pop_front();
                }
            } else if record.invocation < from.unwrap_or(1) as usize {
                return;
            }
            if turn.is_some_and(|end| end >= 0 && record.invocation > end as usize) {
                return;
            }
            records.push_back(record);
        })
        .map_err(persisted_format_error)?;
        let (first, last) = bounds(scan.replay.next_invocation - 1, from, turn)?;
        let mut draft = None;
        let copy_through = last - usize::from(edit);
        while let Some(record) = records.pop_back_if(|r| r.invocation > copy_through) {
            if record.invocation == last
                && let Event::InvocationStarted {
                    prompt,
                    attachments,
                    ..
                } = record.event
            {
                let attachments = attachments
                    .iter()
                    .map(|reference| super::load_attachment(session, reference))
                    .collect::<Result<Vec<_>>>()?;
                let paths = attachments
                    .iter()
                    .map(|a| session.attachments_dir.join(super::attachment_filename(a)))
                    .collect();
                draft = Some(Draft {
                    prompt,
                    attachments,
                    paths,
                });
            }
        }
        let mut retained = Vec::from(records);
        if first != 1 {
            // Compaction boundaries address the original prefix by WAL sequence.
            retained.retain(|record| !matches!(record.event, Event::Compaction { .. }));
            for (index, record) in retained.iter_mut().enumerate() {
                record.invocation -= first - 1;
                record.seq = index as u64 + 1;
            }
        }
        if let Some(record) = retained.last()
            && !matches!(record.event, Event::InvocationEnded { .. })
        {
            retained.push(Record {
                seq: record.seq + 1,
                invocation: record.invocation,
                at: now(),
                event: Event::InvocationEnded {
                    status: InvocationEnd::Interrupted,
                },
            });
        }
        let fork = Fork(retained);
        fork.verify_attachments(session, scan.created_at)?;
        Ok((fork, draft))
    }
}

impl Fork {
    fn verify_attachments(&self, session: &Session, created_at: DateTime<Utc>) -> Result<()> {
        if self
            .0
            .iter()
            .all(|record| record.event.attachments().is_empty())
        {
            return Ok(());
        }
        // Trimming can remove a compaction and make old attachments necessary again.
        let mut replay = Replay::new(created_at);
        for record in &self.0 {
            replay
                .apply(record, created_at)
                .map_err(|message| invalid(&session.log_path, message))?;
        }
        for boundary in replay.context.into_iter().flatten() {
            let record = &self.0[boundary.seq as usize - 1];
            for reference in record.event.attachments() {
                super::load_attachment(session, reference)?;
            }
        }
        Ok(())
    }
}

pub(super) fn create(session: &Session, file: &mut File, fork: Fork) -> Result<()> {
    let header = Header {
        kind: "session".into(),
        version: VERSION,
        id: session.id.clone(),
        created_at: now(),
    };
    file.write_all(&encode(&header, &session.log_path)?)
        .map_err(|e| Error::io("write header to", &session.log_path, e))?;
    for mut record in fork.0 {
        record.at.clone_from(&header.created_at);
        file.write_all(&encode(&record, &session.log_path)?)
            .map_err(|e| Error::io("write fork to", &session.log_path, e))?;
    }
    Ok(())
}

fn encode(record: &impl Serialize, path: &Path) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(record)
        .map_err(|e| Error::Message(format!("encode {}: {e}", path.display())))?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// The writer owns the exclusive lock, and never rereads or replaces the log.
/// If a write/flush fails its state is no longer safe to use.
pub struct SessionWriter {
    guard: SessionWriteGuard,
    file: File,
    replay: Replay,
    // The last fully paired checkpoint confirmed by a usable model response.
    accepted_checkpoints: usize,
    poisoned: bool,
}

impl SessionWriter {
    pub(super) fn open(guard: SessionWriteGuard) -> Result<(Self, Vec<Message>)> {
        let session = &guard.0.session;
        let file = open(session, true)?;
        let (
            Scan {
                replay,
                valid_len,
                torn_tail,
                ..
            },
            invocations,
        ) = read_log(&file, session)?;
        // Verify retained blobs before repairing a torn tail.
        let history = session_history(session, invocations).map_err(persisted_format_error)?;
        if torn_tail {
            file.set_len(valid_len)
                .map_err(|e| Error::io("repair torn tail of", &session.log_path, e))?;
            super::sync_file(&file, &session.log_path)?;
        }
        let mut writer = Self {
            guard,
            file,
            replay,
            accepted_checkpoints: 0,
            poisoned: false,
        };
        if writer.replay.active.is_some() {
            // Recovery is not new activity in the old invocation.
            let at = writer.replay.updated_at.to_rfc3339();
            writer.append_at(
                [Event::InvocationEnded {
                    status: InvocationEnd::Interrupted,
                }],
                &at,
            )?;
        }
        Ok((writer, history))
    }

    pub(super) fn session(&self) -> &Session {
        &self.guard.0.session
    }

    /// Record the effective call before allowing it to execute.
    pub fn record_tool_intent(
        &mut self,
        dispatch_id: u64,
        step: usize,
        call_id: String,
        name: String,
        args: serde_json::Value,
    ) -> Result<()> {
        self.append([Event::ToolIntent {
            dispatch_id,
            step,
            call_id,
            name,
            args,
        }])
    }

    pub fn record_tool_outcome(&mut self, dispatch_id: u64, outcome: ToolOutcome) -> Result<()> {
        self.append([Event::ToolOutcome {
            dispatch_id,
            outcome,
        }])
    }

    /// The caller counts messages in the unprojected invocation input,
    /// excluding the provider preamble and including the pinned prompt.
    pub fn record_compaction(&mut self, prefix_len: usize, summary: String) -> Result<()> {
        let through = self
            .replay
            .boundary(prefix_len)
            .ok_or_else(|| invalid(&self.session().log_path, "invalid compaction boundary"))?;
        self.append([Event::Compaction {
            version: COMPACTION_VERSION,
            through,
            prefix_len,
            summary,
        }])
    }

    /// Remember the current checkpoint once the model has responded to it.
    /// This is written to the log only if the invocation ends in failure.
    pub fn mark_checkpoint_accepted(&mut self) -> Result<()> {
        let path = &self.guard.0.session.log_path;
        if self.poisoned {
            return Err(invalid(path, "writer is unusable after an append failure"));
        }
        if self.replay.active.is_none() {
            return Err(invalid(path, "no active invocation"));
        }
        self.accepted_checkpoints = self.replay.checkpoint_ends.len();
        Ok(())
    }

    /// Retain the last accepted exchange on replay, or only a note if none was accepted.
    pub fn fail(&mut self, category: FailureCategory) -> Result<()> {
        self.append([Event::InvocationEnded {
            status: InvocationEnd::Failed {
                category,
                accepted_checkpoints: self.accepted_checkpoints,
            },
        }])
    }

    pub fn interrupt(&mut self) -> Result<()> {
        self.append([Event::InvocationEnded {
            status: InvocationEnd::Interrupted,
        }])
    }

    pub(super) fn append(&mut self, events: impl IntoIterator<Item = Event>) -> Result<()> {
        self.append_at(events, &now())
    }

    fn append_at(&mut self, events: impl IntoIterator<Item = Event>, at: &str) -> Result<()> {
        let path = &self.guard.0.session.log_path;
        if self.poisoned {
            return Err(invalid(path, "writer is unusable after an append failure"));
        }
        self.poisoned = true;
        let mut bytes = Vec::new();
        let timestamp = timestamp(at, path)?;
        for event in events {
            let record = Record {
                seq: self.replay.next_seq,
                invocation: self.replay.active.unwrap_or(self.replay.next_invocation),
                at: at.into(),
                event,
            };
            let frame = encode(&record, path)?;
            // Serialization can succeed at depths the WAL decoder rejects.
            // Check the full envelope before any frame in the batch is written.
            let line = record.seq + 1;
            let record = serde_json::from_slice::<Record>(&frame)
                .map_err(|error| invalid(path, format!("line {line}: {error}")))?;
            self.replay
                .apply(&record, timestamp)
                .map_err(|e| invalid(path, e))?;
            if matches!(record.event, Event::InvocationEnded { .. }) {
                self.accepted_checkpoints = 0;
            }
            bytes.extend(frame);
        }
        if !bytes.is_empty() {
            self.file
                .write_all(&bytes)
                .map_err(|e| Error::io("append to", path, e))?;
            super::sync_file(&self.file, path)?;
        }
        self.poisoned = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lm_core::Cancellation;

    #[tokio::test]
    async fn consecutive_assistant_messages_across_checkpoints_are_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let context = crate::context::initialize(temp.path()).unwrap();
        let cancel = Cancellation::new();
        let session = super::super::create(&context, &cancel).await.unwrap();
        let (mut writer, _) = session
            .lock_exclusive(&cancel)
            .await
            .unwrap()
            .start("test".into(), "mock".into(), "test".into(), &[])
            .unwrap();
        writer
            .record_checkpoint([&Message::assistant("last")])
            .unwrap();
        let before = std::fs::read(&session.log_path).unwrap();
        let error = writer
            .record_checkpoint([&Message::assistant("adjacent")])
            .unwrap_err();
        assert!(error.to_string().contains("consecutive assistant messages"));
        assert_eq!(std::fs::read(&session.log_path).unwrap(), before);
    }

    #[tokio::test]
    async fn append_rejects_an_unreadable_frame_without_writing_the_batch() {
        let temp = tempfile::tempdir().unwrap();
        let context = crate::context::initialize(temp.path()).unwrap();
        let cancel = Cancellation::new();
        let session = super::super::create(&context, &cancel).await.unwrap();
        let guard = session.lock_exclusive(&cancel).await.unwrap();
        let (mut writer, _) = guard
            .start("test".into(), "mock".into(), "test".into(), &[])
            .unwrap();
        let intent = |dispatch_id: u64, depth: usize| Event::ToolIntent {
            dispatch_id,
            step: 1,
            call_id: dispatch_id.to_string(),
            name: "bash".into(),
            // Valid in isolation. The record envelope adds a level of nesting.
            args: serde_json::from_str(&format!(
                "{}0{}",
                "{\"a\":".repeat(depth),
                "}".repeat(depth)
            ))
            .unwrap(),
        };
        writer.append([intent(1, 126)]).unwrap();
        let prefix = std::fs::read(&session.log_path).unwrap();
        let error = writer.append([intent(2, 1), intent(3, 127)]).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("line 5: recursion limit exceeded")
        );
        drop(writer);
        assert_eq!(std::fs::read(&session.log_path).unwrap(), prefix);
        let log = session.lock_shared(&cancel).await.unwrap().load().unwrap();
        assert_eq!(log.invocations[0].events.len(), 1);
        assert_eq!(
            log.invocations[0].tools().collect::<Vec<_>>(),
            [("bash", None)]
        );
    }

    #[tokio::test]
    async fn io_failures_poison_the_writer() {
        let temp = tempfile::tempdir().unwrap();
        let context = crate::context::initialize(temp.path()).unwrap();
        let cancel = Cancellation::new();
        let session = super::super::create(&context, &cancel).await.unwrap();
        let original = std::fs::read(&session.log_path).unwrap();
        let guard = session.lock_exclusive(&cancel).await.unwrap();
        let (mut writer, _) = SessionWriter::open(guard).unwrap();
        let begin = || Event::InvocationStarted {
            prompt: "test".into(),
            provider: "mock".into(),
            model: "test".into(),
            attachments: Vec::new(),
        };
        writer.file = File::open(&session.log_path).unwrap();
        assert!(matches!(
            writer.append([begin()]),
            Err(Error::Io {
                action: "append to",
                ..
            })
        ));
        writer.file = open(&session, true).unwrap();
        assert!(
            writer
                .append([begin()])
                .unwrap_err()
                .to_string()
                .contains("writer is unusable")
        );
        drop(writer);
        assert_eq!(std::fs::read(&session.log_path).unwrap(), original);

        #[cfg(target_os = "linux")]
        {
            let guard = session.lock_exclusive(&cancel).await.unwrap();
            let (mut writer, _) = SessionWriter::open(guard).unwrap();
            // Writes to /dev/null succeed, but fsync returns EINVAL.
            writer.file = OpenOptions::new().append(true).open("/dev/null").unwrap();
            assert!(matches!(
                writer.append([begin()]),
                Err(Error::Io { action: "sync", .. })
            ));
            writer.file = open(&session, true).unwrap();
            assert!(
                writer
                    .append([begin()])
                    .unwrap_err()
                    .to_string()
                    .contains("writer is unusable")
            );
            assert_eq!(std::fs::read(&session.log_path).unwrap(), original);
        }
    }
}
