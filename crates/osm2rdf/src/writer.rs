//! Writing statements into numbered `osm-000001.ttl.gz` files, or into one uncompressed stream.
//!
//! Statements come in batches from many threads. One thread cuts them into files of about the maximum size, and
//! several others compress and write the files, as the Python importer's writer processes do.
//!
//! In stream mode ([`Writer::start_stream`]) a single thread writes the statements in the order they come, as one
//! Turtle document: the prefixes once at its start, every statement ending a line with ` .`, and the latest
//! modification time once at its end. That is what a reader that parses in parallel blocks, such as QLever's, needs.
//! [`Writer::start_export`] writes the same document with a trailer of the caller's.

use std::fs::File;
use std::io::{self, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use flate2::Compression;
use flate2::write::GzEncoder;
use log::info;

use crate::parser::Statement;
use crate::rdf;

/// The statements of one file.
struct Job {
    index: u32,
    statements: Vec<Statement>,
    /// The latest timestamp of any statement written so far, this file's included, in milliseconds.
    last_timestamp: i64,
}

pub struct Writer {
    /// For an export: whether the trailer may be written when the input ends. Without it, a document that ends because
    /// its producer failed or panicked would end like a whole one.
    complete: Option<Arc<AtomicBool>>,
    sender: SyncSender<Vec<Statement>>,
    cutter: Option<JoinHandle<()>>,
    writers: Vec<JoinHandle<io::Result<()>>>,
}

/// The size of the buffer in front of the stream: big, to make few and large writes into a pipe.
const STREAM_BUFFER: usize = 8 << 20;

impl Writer {
    /// Starts the threads. A file is closed once its statements are over `max_file_size` bytes. Files are gzipped at
    /// `level`, 0 to 9.
    pub fn start(output_dir: &Path, max_file_size: usize, writers: usize, level: u32) -> Self {
        let (sender, batches) = sync_channel::<Vec<Statement>>(writers * 2);
        let (job_sender, jobs) = sync_channel::<Job>(writers);
        let jobs = Arc::new(Mutex::new(jobs));

        let cutter = thread::Builder::new()
            .name("file_cutter".into())
            .spawn(move || cut_files(&batches, &job_sender, max_file_size))
            .unwrap();

        let writers = (0..writers)
            .map(|i| {
                let jobs = Arc::clone(&jobs);
                let dir = output_dir.to_path_buf();
                thread::Builder::new()
                    .name(format!("gz_writer #{i}"))
                    .spawn(move || write_files(&dir, &jobs, level))
                    .unwrap()
            })
            .collect();

        Self {
            complete: None,
            sender,
            cutter: Some(cutter),
            writers,
        }
    }

    /// Starts one thread that writes all statements, in the order they are sent, to `out` as a single uncompressed
    /// Turtle document. Nothing but the Turtle may be written to `out`. A write error stops the thread, which makes
    /// the next [`send`](Self::send) fail, and [`finish`](Self::finish) returns it.
    pub fn start_stream<W: io::Write + Send + 'static>(out: W) -> Self {
        let (sender, batches) = sync_channel::<Vec<Statement>>(8);
        let writer = thread::Builder::new()
            .name("stream_writer".into())
            .spawn(move || {
                write_stream(&batches, BufWriter::with_capacity(STREAM_BUFFER, out), None)
            })
            .unwrap();
        Self {
            complete: None,
            sender,
            cutter: None,
            writers: vec![writer],
        }
    }

    /// As [`start_stream`](Self::start_stream), but the document always has the prefixes, even with no statements, and
    /// ends with `trailer` instead of the latest modification time of the statements: a state knows the time of its
    /// data, which the objects' times do not say. The trailer is written only by [`finish_complete`](Self::finish_complete):
    /// a writer that is dropped or [`finish`](Self::finish)ed ends the document without it, so an export that failed
    /// is not taken for a whole one.
    pub fn start_export<W: io::Write + Send + 'static>(out: W, trailer: String) -> Self {
        let (sender, batches) = sync_channel::<Vec<Statement>>(8);
        let complete = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&complete);
        let writer = thread::Builder::new()
            .name("stream_writer".into())
            .spawn(move || {
                write_stream(
                    &batches,
                    BufWriter::with_capacity(STREAM_BUFFER, out),
                    Some((&trailer, &done)),
                )
            })
            .unwrap();
        Self {
            complete: Some(complete),
            sender,
            cutter: None,
            writers: vec![writer],
        }
    }

    /// Queues statements for writing. Fails only if the writing has stopped, because of an error.
    pub fn send(&self, batch: Vec<Statement>) -> io::Result<()> {
        self.sender
            .send(batch)
            .map_err(|_| io::Error::other("writing the output files has failed"))
    }

    /// As [`finish`](Self::finish), for an input that ended whole: an export's trailer is written.
    pub fn finish_complete(self) -> io::Result<()> {
        if let Some(complete) = &self.complete {
            complete.store(true, Ordering::SeqCst);
        }
        self.finish()
    }

    /// Writes what is left, and returns the first error of any writer.
    pub fn finish(self) -> io::Result<()> {
        drop(self.sender);
        if let Some(cutter) = self.cutter {
            cutter.join().expect("the file cutter panicked");
        }
        let mut result = Ok(());
        for writer in self.writers {
            let r = writer.join().expect("a gz writer panicked");
            if result.is_ok() {
                result = r;
            }
        }
        result
    }
}

fn cut_files(batches: &Receiver<Vec<Statement>>, jobs: &SyncSender<Job>, max_file_size: usize) {
    // File numbers start at 1, as the Python importer's do
    let mut next_index = 1;
    let mut last_timestamp = 0_i64;
    let mut current = Vec::new();
    let mut size = 0_usize;

    let mut flush = |statements: Vec<Statement>, last_timestamp: i64| {
        let job = Job {
            index: next_index,
            statements,
            last_timestamp,
        };
        next_index += 1;
        jobs.send(job).is_ok()
    };

    while let Ok(batch) = batches.recv() {
        for statement in batch {
            last_timestamp = last_timestamp.max(statement.ts);
            size += statement.val.len();
            current.push(statement);
            if size > max_file_size {
                size = 0;
                if !flush(std::mem::take(&mut current), last_timestamp) {
                    return;
                }
            }
        }
    }
    if !current.is_empty() {
        flush(current, last_timestamp);
    }
}

fn write_stream<W: io::Write>(
    batches: &Receiver<Vec<Statement>>,
    mut out: BufWriter<W>,
    export: Option<(&str, &AtomicBool)>,
) -> io::Result<()> {
    let mut last_timestamp = 0_i64;
    let mut started = export.is_some();
    if started {
        out.write_all(rdf::file_header().as_bytes())?;
    }
    // On an error, the receiver is dropped on return, which fails the senders' next `send`
    while let Ok(batch) = batches.recv() {
        if !started {
            out.write_all(rdf::file_header().as_bytes())?;
            started = true;
        }
        for s in batch {
            last_timestamp = last_timestamp.max(s.ts);
            write!(out, "{}:{}\n{}\n", s.elem, s.id, s.val)?;
        }
    }
    let trailer = match export {
        // An export whose producer did not finish ends without it
        Some((trailer, complete)) => complete.load(Ordering::SeqCst).then(|| trailer.to_owned()),
        None => rdf::date_modified_trailer(last_timestamp).filter(|_| started),
    };
    if let Some(trailer) = trailer {
        out.write_all(trailer.as_bytes())?;
    }
    out.flush()
}

fn write_files(dir: &Path, jobs: &Mutex<Receiver<Job>>, level: u32) -> io::Result<()> {
    loop {
        // Hold the lock only while waiting for a job
        let job = jobs.lock().unwrap().recv();
        let Ok(job) = job else {
            return Ok(());
        };
        let path = dir.join(format!("osm-{:06}.ttl.gz", job.index));
        write_file(&path, &job, level)?;
    }
}

fn write_file(path: &PathBuf, job: &Job, level: u32) -> io::Result<()> {
    info!("Creating {}", path.display());
    // Level 1: fast, and QLever reads it as well
    // (the Python importer compresses at level 3)
    let file = BufWriter::new(File::create(path)?);
    let mut gz = GzEncoder::new(file, Compression::new(level));
    gz.write_all(rdf::file_header().as_bytes())?;
    for s in &job.statements {
        write!(gz, "{}:{}\n{}\n", s.elem, s.id, s.val)?;
    }
    if let Some(trailer) = rdf::date_modified_trailer(job.last_timestamp) {
        gz.write_all(trailer.as_bytes())?;
    }
    gz.finish()?.flush()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Read as _;

    use flate2::read::GzDecoder;

    use super::*;
    use crate::str_builder::StringBuf;
    use crate::utils::{Element, ElementInfo};

    fn statement(id: i64, ts: i64) -> Statement {
        let info = ElementInfo {
            milli_timestamp: ts,
            ..ElementInfo::default()
        };
        let val = crate::rdf::node(
            [("a", "b")].into_iter(),
            crate::rdf::LatLon { lat: 0.0, lon: 0.0 },
            &info,
        )
        .unwrap();
        Statement {
            elem: Element::Node,
            id,
            ts,
            val: StringBuf { buf: val.buf },
        }
    }

    fn read(path: &Path) -> String {
        let mut text = String::new();
        GzDecoder::new(File::open(path).unwrap())
            .read_to_string(&mut text)
            .unwrap();
        text
    }

    #[test]
    fn files_are_cut_by_size_and_numbered_from_one() {
        let dir = tempfile::tempdir().unwrap();
        // Each statement is over 100 bytes, so every one ends a file
        let writer = Writer::start(dir.path(), 100, 2, 3);
        writer
            .send(vec![
                statement(1, 1_388_534_400_000),
                statement(2, 1_388_534_500_000),
            ])
            .unwrap();
        writer.send(vec![statement(3, 1_000_000)]).unwrap();
        writer.finish().unwrap();

        let mut names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "osm-000001.ttl.gz",
                "osm-000002.ttl.gz",
                "osm-000003.ttl.gz"
            ]
        );

        let first = read(&dir.path().join("osm-000001.ttl.gz"));
        assert!(first.starts_with(&rdf::file_header()));
        assert!(first.contains("\nosmnode:1\nosmt:a \"b\";\n"));
        assert!(!first.contains("osmnode:2"));
        // the latest time so far, and a newline after it
        assert!(first.ends_with(
            "\nosmroot: schema:dateModified \"2014-01-01T00:00:00Z\"^^xsd:dateTime .\n"
        ));
        let second = read(&dir.path().join("osm-000002.ttl.gz"));
        assert!(second.contains("osmnode:2") && second.ends_with("T00:01:40Z\"^^xsd:dateTime .\n"));
        // the third has only an old statement, and the file keeps the latest time of the files before
        let third = read(&dir.path().join("osm-000003.ttl.gz"));
        assert!(third.contains("osmnode:3") && third.ends_with("T00:01:40Z\"^^xsd:dateTime .\n"));
    }

    /// A writer into memory that the test can read while the writer thread owns the other handle.
    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Shared {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn stream_has_the_statements_of_the_files_with_one_prefix_block() {
        let statements = || {
            vec![
                vec![
                    statement(1, 1_388_534_400_000),
                    statement(2, 1_388_534_500_000),
                ],
                vec![statement(3, 1_000_000)],
            ]
        };
        let dir = tempfile::tempdir().unwrap();
        let writer = Writer::start(dir.path(), 1 << 20, 1, 3);
        for batch in statements() {
            writer.send(batch).unwrap();
        }
        writer.finish().unwrap();
        let file = read(&dir.path().join("osm-000001.ttl.gz"));

        let out = Shared::default();
        let writer = Writer::start_stream(out.clone());
        for batch in statements() {
            writer.send(batch).unwrap();
        }
        writer.finish().unwrap();
        let stream = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();

        // One file holds everything, so the two are the same text; and the stream has no gzip or log text
        assert_eq!(stream, file);
        assert_eq!(stream.matches("@prefix").count(), rdf::PREFIXES.len());
        assert!(stream.starts_with(&rdf::file_header()));
        assert_eq!(stream.matches("dateModified").count(), 1);
        assert!(stream.ends_with("T00:01:40Z\"^^xsd:dateTime .\n"));
        // The statements come in the order sent, each line ending a statement
        assert!(stream.find("osmnode:1\n").unwrap() < stream.find("osmnode:3\n").unwrap());
        assert!(stream.lines().all(|l| l.is_empty() || !l.ends_with(',')));
    }

    #[test]
    fn an_export_has_its_trailer_only_if_it_finished_whole() {
        let trailer = "\nosmroot: osmm:applied \"1:1:1\" .\n";
        let write = |whole: bool| {
            let out = Shared::default();
            let writer = Writer::start_export(out.clone(), trailer.to_owned());
            writer.send(vec![statement(1, 0)]).unwrap();
            if whole {
                writer.finish_complete().unwrap();
            } else {
                writer.finish().unwrap();
            }
            String::from_utf8(out.0.lock().unwrap().clone()).unwrap()
        };
        let (whole, cut) = (write(true), write(false));
        assert!(whole.ends_with(trailer) && whole.starts_with(&rdf::file_header()));
        assert!(!cut.contains("osmm:applied") && cut.contains("osmnode:1"));
        // Dropped, as when a thread panics
        let out = Shared::default();
        let writer = Writer::start_export(out.clone(), trailer.to_owned());
        writer.send(vec![statement(1, 0)]).unwrap();
        drop(writer);
        thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            !String::from_utf8(out.0.lock().unwrap().clone())
                .unwrap()
                .contains("osmm:applied")
        );
    }

    #[test]
    fn stream_with_nothing_is_empty() {
        let out = Shared::default();
        Writer::start_stream(out.clone()).finish().unwrap();
        assert!(out.0.lock().unwrap().is_empty());
    }

    /// Accepts some bytes and then fails, as a pipe does when its reader has died.
    struct Broken(usize);

    impl io::Write for Broken {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.0 == 0 {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            let n = buf.len().min(self.0);
            self.0 -= n;
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn stream_write_error_fails_the_senders_and_finish() {
        let writer = Writer::start_stream(Broken(10));
        // The buffer is bigger than the data, so the error comes at the flush at the end, or earlier with more data
        let mut sent = Ok(());
        for i in 0..100_000 {
            sent = writer.send(vec![statement(i, 0)]);
            if sent.is_err() {
                break;
            }
        }
        let finished = writer.finish();
        assert!(sent.is_err() || finished.is_err());
        assert_eq!(finished.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn no_statements_no_files() {
        let dir = tempfile::tempdir().unwrap();
        Writer::start(dir.path(), 100, 1, 3).finish().unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn old_files_only_get_no_trailer() {
        let dir = tempfile::tempdir().unwrap();
        let writer = Writer::start(dir.path(), 1 << 20, 1, 3);
        writer.send(vec![statement(1, 1_000_000)]).unwrap();
        writer.finish().unwrap();
        let text = read(&dir.path().join("osm-000001.ttl.gz"));
        assert!(!text.contains("dateModified") && text.ends_with(".\n\n"));
    }
}
