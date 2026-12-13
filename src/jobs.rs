use crate::media::{self, Kind, Options, Tools, Update};
use crossbeam_channel::{Receiver, Sender, unbounded};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
};
use walkdir::WalkDir;

#[derive(Debug, Clone)]
pub struct Job {
    pub id: usize,
    pub kind: Kind,
    pub input: PathBuf,
    pub output: PathBuf,
    pub options: Options,
    pub input_bytes: u64,
}

#[derive(Debug)]
pub enum Event {
    Queued(Job),
    Started(usize),
    Update(usize, Update),
    Finished(usize, Result<u64, String>),
    Cancelled(usize),
    ScanProblem(String),
    ScanDone,
}

type Post = Arc<dyn Fn(Event) + Send + Sync>;

/// Scan-and-queue request, a manual "start this job now" request, or a clear.
enum Request {
    Submit(Vec<PathBuf>, Options, Arc<media::Cancellation>),
    Compress(usize, Arc<media::Cancellation>),
    ClearPending,
}

pub struct Queue {
    requests: Sender<Request>,
    cancellation: Arc<media::Cancellation>,
    pub events: Receiver<Event>,
}

impl Queue {
    /// Manual mode used by the GUI: submitted files are queued and wait for a
    /// per-row Compress action before any encoding starts.
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self::spawn(wake, false)
    }

    /// Batch mode used by the CLI: every submitted file starts immediately.
    pub fn new_auto(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self::spawn(wake, true)
    }

    fn spawn(wake: impl Fn() + Send + Sync + 'static, auto_start: bool) -> Self {
        let (tx_events, events) = unbounded();
        let post: Post = Arc::new(move |event| {
            if tx_events.send(event).is_ok() {
                wake();
            }
        });
        let (requests, incoming) = unbounded();
        thread::spawn(move || coordinate(incoming, post, auto_start));
        Self {
            requests,
            events,
            cancellation: Arc::default(),
        }
    }

    pub fn submit(&self, inputs: Vec<PathBuf>, options: Options) {
        let _ = self
            .requests
            .send(Request::Submit(inputs, options, self.cancellation.clone()));
    }

    /// Start compression for one already queued job (manual mode).
    pub fn compress(&self, id: usize) {
        let _ = self
            .requests
            .send(Request::Compress(id, self.cancellation.clone()));
    }

    pub fn cancel(&mut self) {
        std::mem::take(&mut self.cancellation).cancel();
    }

    /// Drop all queued-but-not-started jobs (used with `cancel` to clear the list).
    pub fn clear(&self) {
        let _ = self.requests.send(Request::ClearPending);
    }
}

fn key(path: &Path) -> OsString {
    if cfg!(windows) {
        path.as_os_str().to_ascii_lowercase()
    } else {
        path.as_os_str().to_owned()
    }
}

fn scan(
    inputs: Vec<PathBuf>,
    filter: Option<Kind>,
    post: &Post,
    cancellation: &media::Cancellation,
) -> Vec<(PathBuf, Kind, u64)> {
    let mut work = Vec::new();
    let mut seen = HashSet::new();
    for input in inputs {
        let entries = WalkDir::new(&input)
            .follow_root_links(true)
            .sort_by_file_name();
        for entry in entries {
            if cancellation.is_cancelled() {
                return work;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    post(Event::ScanProblem(error.to_string()));
                    continue;
                }
            };
            let path = entry.path();
            let Some(kind) = media::kind(path).filter(|kind| filter.is_none_or(|f| f == *kind))
            else {
                continue;
            };
            if !(entry.file_type().is_file() || (entry.depth() == 0 && path.is_file())) {
                continue;
            }
            // Never enqueue another worker's in-progress temporary output.
            if path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(".compress-"))
            {
                continue;
            }
            let absolute = match dunce::canonicalize(path) {
                Ok(path) => path,
                Err(error) => {
                    post(Event::ScanProblem(format!("{}: {error}", path.display())));
                    continue;
                }
            };
            if seen.insert(key(&absolute)) {
                let size = entry.metadata().map(|m| m.len()).unwrap_or_default();
                let mut input = absolute;
                // Keep the supplied extension on explicit file links.
                if entry.path_is_symlink()
                    && let Ok(alias) = std::path::absolute(path)
                {
                    input = alias;
                }
                work.push((input, kind, size));
            }
        }
    }
    work
}

fn spawn_workers(
    jobs: &Receiver<(Job, Arc<media::Cancellation>)>,
    post: &Post,
    tools: &Arc<Tools>,
    outputs: &Arc<Mutex<HashSet<OsString>>>,
) {
    for _ in 0..4 {
        let (jobs, post, tools, outputs) =
            (jobs.clone(), post.clone(), tools.clone(), outputs.clone());
        thread::spawn(move || {
            for (job, cancellation) in jobs {
                if !cancellation.is_cancelled() {
                    post(Event::Started(job.id));
                }
                let result = media::convert(
                    &tools,
                    &job.input,
                    &job.output,
                    job.kind,
                    &job.options,
                    &cancellation,
                    |update| {
                        post(Event::Update(job.id, update));
                    },
                );
                outputs.lock().unwrap().remove(&key(&job.output));
                if result
                    .as_ref()
                    .is_err_and(|error| error.is::<media::Cancelled>())
                {
                    post(Event::Cancelled(job.id));
                } else {
                    post(Event::Finished(
                        job.id,
                        result.map_err(|error| format!("{error:#}")),
                    ));
                }
            }
        });
    }
}

fn coordinate(incoming: Receiver<Request>, post: Post, auto_start: bool) {
    let (tx_jobs, jobs) = unbounded::<(Job, Arc<media::Cancellation>)>();
    let tools = Arc::new(Tools::default());
    let outputs = Arc::new(Mutex::new(HashSet::new()));
    let mut id = 0;
    let mut workers_started = false;
    // Jobs that wait for a manual Compress action (manual mode only). Jobs keep
    // no cancellation here so a Stop does not block them; the current queue
    // cancellation is attached when they are dispatched.
    let mut pending: HashMap<usize, Job> = HashMap::new();
    for request in incoming {
        match request {
            Request::Submit(paths, options, cancellation) => {
                let files = scan(paths, options.only, &post, &cancellation);
                if !files.is_empty() && !workers_started && auto_start {
                    spawn_workers(&jobs, &post, &tools, &outputs);
                    workers_started = true;
                }
                for (input, kind, input_bytes) in files {
                    if cancellation.is_cancelled() {
                        break;
                    }
                    let mut reserved = outputs.lock().unwrap();
                    let output = (1..)
                        .find_map(|serial| {
                            let output = options.output_name(&input, kind, serial);
                            let name = key(&output);
                            // Refuse to overwrite any existing media, including a previous conversion
                            // that might itself be queued as an input.
                            match output.symlink_metadata() {
                                Ok(_) => None,
                                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                                    reserved.insert(name).then_some(Ok(output))
                                }
                                Err(err) => Some(Err(err)),
                            }
                        })
                        .expect("output path iterator is infinite");
                    drop(reserved);
                    let output = match output {
                        Ok(path) => path,
                        Err(error) => {
                            post(Event::ScanProblem(format!("{}: {error}", input.display())));
                            continue;
                        }
                    };
                    let job = Job {
                        id,
                        kind,
                        input,
                        output,
                        options: options.clone(),
                        input_bytes,
                    };
                    id += 1;
                    post(Event::Queued(job.clone()));
                    if auto_start {
                        let _ = tx_jobs.send((job, cancellation.clone()));
                    } else {
                        pending.insert(job.id, job);
                    }
                }
                post(Event::ScanDone);
            }
            Request::Compress(job_id, cancellation) => {
                let Some(job) = pending.remove(&job_id) else {
                    continue;
                };
                if !workers_started {
                    spawn_workers(&jobs, &post, &tools, &outputs);
                    workers_started = true;
                }
                let _ = tx_jobs.send((job, cancellation));
            }
            Request::ClearPending => {
                pending.clear();
            }
        }
    }
}
