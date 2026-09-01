use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::flatjson::FlatJson;
use crate::jsonparser::{self, ParseError};

#[derive(Debug, PartialEq, Eq)]
pub enum FollowError {
    InvalidUtf8,
    InvalidJson(String),
    IncompleteJson,
}

#[derive(Debug, PartialEq, Eq)]
pub struct FollowUpdate {
    pub batches: Vec<String>,
    pub error: Option<FollowError>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum FollowEvent {
    Batch(String),
    Eof,
    Error(String),
}

impl std::fmt::Display for FollowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUtf8 => write!(f, "input is not valid UTF-8"),
            Self::InvalidJson(message) => write!(f, "invalid JSON input: {message}"),
            Self::IncompleteJson => write!(f, "incomplete JSON input at stdin EOF"),
        }
    }
}

pub struct JsonFollower {
    pending: Vec<u8>,
}

impl JsonFollower {
    pub fn new() -> Self {
        Self {
            pending: Vec::new(),
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> FollowUpdate {
        self.pending.extend_from_slice(chunk);

        let mut batches = Vec::new();
        let mut search_start = 0;

        while let Some(relative_boundary) = self.pending[search_start..]
            .iter()
            .position(|byte| *byte == b'\n')
        {
            let boundary = search_start + relative_boundary;
            let candidate = &self.pending[..=boundary];

            let parsed = match parse_candidate(candidate) {
                Ok(parsed) => parsed,
                Err(error) => {
                    return FollowUpdate {
                        batches,
                        error: Some(error),
                    };
                }
            };

            match parsed {
                Some(batch) => {
                    batches.push(batch);
                    self.pending.drain(..=boundary);
                    search_start = 0;
                }
                None => search_start = boundary + 1,
            }
        }

        FollowUpdate {
            batches,
            error: None,
        }
    }

    pub fn finish(&mut self) -> FollowUpdate {
        if self.pending.is_empty() || is_trivia(&self.pending) {
            self.pending.clear();
            return FollowUpdate {
                batches: Vec::new(),
                error: None,
            };
        }

        match parse_candidate(&self.pending) {
            Ok(Some(batch)) => {
                self.pending.clear();
                FollowUpdate {
                    batches: vec![batch],
                    error: None,
                }
            }
            Ok(None) => FollowUpdate {
                batches: Vec::new(),
                error: Some(FollowError::IncompleteJson),
            },
            Err(error) => FollowUpdate {
                batches: Vec::new(),
                error: Some(error),
            },
        }
    }

    fn reset(&mut self) {
        self.pending.clear();
    }
}

impl Default for JsonFollower {
    fn default() -> Self {
        Self::new()
    }
}

fn parse_candidate(candidate: &[u8]) -> Result<Option<String>, FollowError> {
    let candidate = std::str::from_utf8(candidate).map_err(|_| FollowError::InvalidUtf8)?;

    match jsonparser::parse_with_outcome(candidate) {
        Ok((rows, pretty_printed, max_depth)) => Ok(Some(
            FlatJson(rows, pretty_printed, max_depth).pretty_printed(),
        )),
        Err(ParseError::Incomplete) => Ok(None),
        Err(ParseError::Invalid(message)) => Err(FollowError::InvalidJson(message)),
    }
}

fn is_trivia(input: &[u8]) -> bool {
    let mut index = 0;

    while index < input.len() {
        match input[index] {
            b' ' | b'\t' | b'\r' | b'\n' => index += 1,
            b'/' if input.get(index + 1) == Some(&b'/') => {
                index += 2;
                while index < input.len() && input[index] != b'\n' {
                    index += 1;
                }
            }
            _ => return false,
        }
    }

    true
}

struct FileFollower {
    path: PathBuf,
    consumed_offset: usize,
    snapshot: Vec<u8>,
    json: JsonFollower,
}

impl FileFollower {
    fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            consumed_offset: 0,
            snapshot: Vec::new(),
            json: JsonFollower::new(),
        }
    }

    fn poll(&mut self) -> Result<Vec<FollowEvent>, String> {
        let path = self.path.clone();
        self.poll_with_reader(|| read_file_contents(&path))
    }

    fn poll_with_reader<F>(&mut self, reader: F) -> Result<Vec<FollowEvent>, String>
    where
        F: FnMut() -> Result<Vec<u8>, String>,
    {
        let Some(contents) = read_stable_snapshot(reader)? else {
            return Ok(Vec::new());
        };

        let file_restarted = contents.len() < self.consumed_offset
            || self.snapshot.len() < self.consumed_offset
            || contents[..self.consumed_offset] != self.snapshot[..self.consumed_offset];
        if file_restarted {
            self.consumed_offset = 0;
            self.json.reset();
        }

        let new_contents = contents[self.consumed_offset..].to_vec();
        self.consumed_offset = contents.len();
        self.snapshot = contents;

        if new_contents.is_empty() {
            return Ok(Vec::new());
        }

        let update = self.json.push(&new_contents);
        let mut events = update
            .batches
            .into_iter()
            .map(FollowEvent::Batch)
            .collect::<Vec<_>>();
        if let Some(error) = update.error {
            events.push(FollowEvent::Error(error.to_string()));
        }
        Ok(events)
    }
}

fn read_file_contents(path: &Path) -> Result<Vec<u8>, String> {
    let mut file = File::open(path)
        .map_err(|err| format!("Unable to open followed file {}: {err}", path.display()))?;
    let mut contents = Vec::new();
    file.read_to_end(&mut contents)
        .map_err(|err| format!("Unable to read followed file: {err}"))?;
    Ok(contents)
}

fn read_stable_snapshot<F>(mut reader: F) -> Result<Option<Vec<u8>>, String>
where
    F: FnMut() -> Result<Vec<u8>, String>,
{
    for _ in 0..2 {
        let first = reader()?;
        let second = reader()?;
        if first == second {
            return Ok(Some(second));
        }
    }

    Ok(None)
}

fn read_events<R: Read, F>(mut input: R, mut emit: F) -> Result<(), String>
where
    F: FnMut(FollowEvent) -> Result<(), String>,
{
    let mut follower = JsonFollower::new();
    let mut buffer = [0; 8192];

    loop {
        let bytes_read = input
            .read(&mut buffer)
            .map_err(|err| format!("Unable to read stdin: {err}"))?;
        if bytes_read == 0 {
            break;
        }

        let update = follower.push(&buffer[..bytes_read]);
        for batch in update.batches {
            emit(FollowEvent::Batch(batch))?;
        }
        if let Some(error) = update.error {
            emit(FollowEvent::Error(error.to_string()))?;
            return Ok(());
        }
    }

    let update = follower.finish();
    for batch in update.batches {
        emit(FollowEvent::Batch(batch))?;
    }
    if let Some(error) = update.error {
        emit(FollowEvent::Error(error.to_string()))?;
    } else {
        emit(FollowEvent::Eof)?;
    }

    Ok(())
}

pub fn spawn<R: Read + Send + 'static>(input: R) -> std::sync::mpsc::Receiver<FollowEvent> {
    let (sender, receiver) = std::sync::mpsc::channel();

    std::thread::spawn(move || {
        if let Err(error) = read_events(input, |event| {
            sender
                .send(event)
                .map_err(|_| "follow event receiver was closed".to_string())
        }) {
            let _ = sender.send(FollowEvent::Error(error));
        }
    });

    receiver
}

fn read_file_events<F>(path: &Path, mut emit: F) -> Result<(), String>
where
    F: FnMut(FollowEvent) -> Result<(), String>,
{
    let mut source = FileFollower::new(path);

    loop {
        for event in source.poll()? {
            let stop = matches!(&event, FollowEvent::Error(_));
            emit(event)?;
            if stop {
                return Ok(());
            }
        }

        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn spawn_file(path: impl Into<PathBuf>) -> std::sync::mpsc::Receiver<FollowEvent> {
    let (sender, receiver) = std::sync::mpsc::channel();
    let path = path.into();

    std::thread::spawn(move || {
        if let Err(error) = read_file_events(&path, |event| {
            sender
                .send(event)
                .map_err(|_| "follow event receiver was closed".to_string())
        }) {
            let _ = sender.send(FollowEvent::Error(error));
        }
    });

    receiver
}

pub fn run<R: Read, W: Write>(input: R, mut output: W) -> Result<(), String> {
    let mut error = None;
    read_events(input, |event| {
        match event {
            FollowEvent::Batch(batch) => write_batch(&mut output, &batch)?,
            FollowEvent::Error(message) => error = Some(message),
            FollowEvent::Eof => {}
        }
        Ok(())
    })?;

    error.map_or(Ok(()), Err)
}

pub fn run_file<W: Write>(path: &Path, mut output: W) -> Result<(), String> {
    let mut error = None;
    read_file_events(path, |event| {
        match event {
            FollowEvent::Batch(batch) => write_batch(&mut output, &batch)?,
            FollowEvent::Error(message) => error = Some(message),
            FollowEvent::Eof => {}
        }
        Ok(())
    })?;

    error.map_or(Ok(()), Err)
}

fn write_batch<W: Write>(output: &mut W, batch: &str) -> Result<(), String> {
    output
        .write_all(batch.as_bytes())
        .map_err(|err| format!("Unable to write follow output: {err}"))?;
    output
        .flush()
        .map_err(|err| format!("Unable to flush follow output: {err}"))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs::{self, OpenOptions};
    use std::io::{self, Cursor};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    static NEXT_TEST_FILE: AtomicUsize = AtomicUsize::new(0);

    struct TestFile {
        path: PathBuf,
    }

    impl TestFile {
        fn new(contents: &[u8]) -> Self {
            let path = std::env::temp_dir().join(format!(
                "jless-follow-test-{}-{}",
                std::process::id(),
                NEXT_TEST_FILE.fetch_add(1, Ordering::Relaxed)
            ));
            fs::write(&path, contents).unwrap();
            Self { path }
        }

        fn append(&self, contents: &[u8]) {
            let mut file = OpenOptions::new().append(true).open(&self.path).unwrap();
            file.write_all(contents).unwrap();
        }

        fn replace(&self, contents: &[u8]) {
            fs::write(&self.path, contents).unwrap();
        }
    }

    impl Drop for TestFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    #[derive(Default)]
    struct FlushTrackingWriter {
        output: Vec<u8>,
        flushes: usize,
    }

    impl Write for FlushTrackingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }

    fn collect(chunks: &[&[u8]]) -> (JsonFollower, Vec<String>) {
        let mut follower = JsonFollower::new();
        let mut batches = Vec::new();
        for chunk in chunks {
            let update = follower.push(chunk);
            assert!(update.error.is_none());
            batches.extend(update.batches);
        }
        (follower, batches)
    }

    #[test]
    fn partial_structures_are_buffered_until_complete() {
        let mut follower = JsonFollower::new();
        assert!(follower.push(b"{\"key\":").batches.is_empty());
        assert!(follower.push(b" 1").batches.is_empty());
        let batches = follower.push(b"}\n").batches;

        assert_eq!(batches, vec!["{\n  \"key\": 1\n}\n"]);

        let (mut follower, batches) = collect(&[b"[1,"]);
        assert!(batches.is_empty());
        assert_eq!(follower.finish().error, Some(FollowError::IncompleteJson));
    }

    #[test]
    fn formatted_values_wait_for_their_closing_boundary() {
        let mut follower = JsonFollower::new();
        assert!(follower.push(b"{\n  \"items\": [\n").batches.is_empty());
        assert!(follower.push(b"1,\n2\n").batches.is_empty());
        let batches = follower.push(b"]\n}\n").batches;
        assert_eq!(batches, vec!["{\n  \"items\": [\n    1,\n    2\n  ]\n}\n"]);
    }

    #[test]
    fn newline_framed_values_are_emitted_in_order() {
        let (mut follower, mut batches) = collect(&[b"{}\n[]\ntrue\nfalse\nnull\n42\n"]);
        batches.extend(follower.finish().batches);

        assert_eq!(
            batches,
            vec!["{}\n", "[]\n", "true\n", "false\n", "null\n", "42\n"]
        );
    }

    #[test]
    fn structural_characters_and_escaped_quotes_inside_strings_are_content() {
        let (mut follower, mut batches) = collect(&[br#"{"text":"}] and \"quoted\""}"#, b"\n"]);
        batches.extend(follower.finish().batches);

        assert_eq!(
            batches,
            vec![
                r#"{
  "text": "}] and \"quoted\""
}
"#
            ]
        );
    }

    #[test]
    fn split_utf8_is_not_reported_as_invalid_input() {
        let input = "{\"text\":\"café\"}\n".as_bytes();
        let split = input.iter().position(|byte| *byte == 0xc3).unwrap() + 1;
        let (mut follower, mut batches) = collect(&[&input[..split], &input[split..]]);
        batches.extend(follower.finish().batches);

        assert_eq!(batches, vec!["{\n  \"text\": \"café\"\n}\n"]);
    }

    #[test]
    fn all_primitive_types_are_emitted_at_newline_or_eof() {
        let (mut follower, mut batches) = collect(&[b"null\ntrue\nfalse\n-1.5\n\"text\""]);
        assert_eq!(batches, vec!["null\n", "true\n", "false\n", "-1.5\n"]);
        batches.extend(follower.finish().batches);

        assert_eq!(batches.last(), Some(&"\"text\"\n".to_string()));
    }

    #[test]
    fn malformed_input_preserves_batches_already_flushed() {
        let mut follower = JsonFollower::new();
        let update = follower.push(b"{\"ok\":true}\n{\"bad\":]\n");
        assert_eq!(update.batches, vec!["{\n  \"ok\": true\n}\n"]);

        assert!(matches!(update.error, Some(FollowError::InvalidJson(_))));
    }

    #[test]
    fn run_flushes_completed_batches_before_reading_eof() {
        let mut output = Vec::new();
        run(Cursor::new(b"{}\n"), &mut output).unwrap();

        assert_eq!(output, b"{}\n");
    }

    #[test]
    fn run_writes_completed_batches_before_reporting_a_later_error() {
        let mut output = Vec::new();
        let error = run(Cursor::new(b"{}\n{\"bad\":]\n"), &mut output).unwrap_err();

        assert_eq!(output, b"{}\n");
        assert!(error.contains("invalid JSON input"));
    }

    #[test]
    fn spawned_reader_sends_owned_batches_and_lifecycle_events() {
        let events: Vec<_> = spawn(Cursor::new(b"{}\n[]\n")).into_iter().collect();

        assert_eq!(
            events,
            vec![
                FollowEvent::Batch("{}\n".to_string()),
                FollowEvent::Batch("[]\n".to_string()),
                FollowEvent::Eof,
            ]
        );
    }

    #[test]
    fn file_source_reads_initial_content_then_waits_for_appends() {
        let file = TestFile::new(b"1\n");
        let mut source = FileFollower::new(&file.path);

        assert_eq!(
            source.poll().unwrap(),
            vec![FollowEvent::Batch("1\n".to_string())]
        );
        assert!(source.poll().unwrap().is_empty());

        file.append(b"2\n");
        assert_eq!(
            source.poll().unwrap(),
            vec![FollowEvent::Batch("2\n".to_string())]
        );
    }

    #[test]
    fn file_source_retains_partial_multiline_values_until_newline() {
        let file = TestFile::new(b"{\n  \"items\": [\n    1,");
        let mut source = FileFollower::new(&file.path);

        assert!(source.poll().unwrap().is_empty());
        file.append(b"\n    2\n  ]\n}\n");

        assert_eq!(
            source.poll().unwrap(),
            vec![FollowEvent::Batch(
                "{\n  \"items\": [\n    1,\n    2\n  ]\n}\n".to_string()
            )]
        );
    }

    #[test]
    fn file_source_does_not_commit_an_unterminated_primitive_at_eof() {
        let file = TestFile::new(b"42");
        let mut source = FileFollower::new(&file.path);

        assert!(source.poll().unwrap().is_empty());
        file.append(b"\n");

        assert_eq!(
            source.poll().unwrap(),
            vec![FollowEvent::Batch("42\n".to_string())]
        );
    }

    #[test]
    fn file_source_restarts_after_truncation() {
        let file = TestFile::new(b"1\n2\n");
        let mut source = FileFollower::new(&file.path);

        assert_eq!(
            source.poll().unwrap(),
            vec![
                FollowEvent::Batch("1\n".to_string()),
                FollowEvent::Batch("2\n".to_string()),
            ]
        );

        file.replace(b"3\n");
        assert_eq!(
            source.poll().unwrap(),
            vec![FollowEvent::Batch("3\n".to_string())]
        );

        file.append(b"4\n");
        assert_eq!(
            source.poll().unwrap(),
            vec![FollowEvent::Batch("4\n".to_string())]
        );
    }

    #[test]
    fn file_source_retries_a_mutating_snapshot_before_processing_it() {
        let file = TestFile::new(b"1\nold");
        let mut source = FileFollower::new(&file.path);
        assert_eq!(
            source.poll().unwrap(),
            vec![FollowEvent::Batch("1\n".to_string())]
        );

        let mut snapshots = vec![
            b"1\nold".to_vec(),
            b"2\n3\n".to_vec(),
            b"2\n3\n".to_vec(),
            b"2\n3\n".to_vec(),
        ];
        let events = source.poll_with_reader(|| Ok(snapshots.remove(0))).unwrap();

        assert_eq!(
            events,
            vec![
                FollowEvent::Batch("2\n".to_string()),
                FollowEvent::Batch("3\n".to_string()),
            ]
        );
    }

    #[test]
    fn file_source_reports_malformed_input_after_prior_batches() {
        let file = TestFile::new(b"1\n{\"bad\":]\n");
        let mut source = FileFollower::new(&file.path);

        let events = source.poll().unwrap();
        assert_eq!(events[0], FollowEvent::Batch("1\n".to_string()));
        assert!(matches!(events[1], FollowEvent::Error(_)));
    }

    #[test]
    fn file_output_flushes_completed_values_before_a_later_error() {
        let file = TestFile::new(b"1\n2\n{\"bad\":]\n");
        let mut output = FlushTrackingWriter::default();

        let error = run_file(&file.path, &mut output).unwrap_err();

        assert_eq!(output.output, b"1\n2\n");
        assert_eq!(output.flushes, 2);
        assert!(error.contains("invalid JSON input"));
    }
}
