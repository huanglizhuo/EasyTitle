//! The `models` message: which files a choice needs, and at most one download
//! of them on its own thread.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::Sender,
    },
    thread,
    time::{Duration, Instant},
};

use tr_core::{AsrChoice, ModelError, Report};

use crate::{
    Event,
    protocol::{Item, Outgoing},
};

const PROGRESS_EVERY: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Model {
    Asr(AsrChoice),
    Mt,
}

impl Model {
    fn item(self, ready: bool) -> Item {
        let (id, name, bytes) = match self {
            Self::Asr(a @ AsrChoice::Cohere2B) => ("2b", "Cohere Transcribe 2.0", a.bytes()),
            Self::Asr(a @ AsrChoice::CohereNano) => {
                ("nano", "Cohere Transcribe 2.0 nano", a.bytes())
            }
            Self::Mt => ("mt", "Hy-MT3 1.8B", tr_core::DEFAULT_MT_BYTES),
        };
        Item {
            id,
            name,
            bytes,
            ready,
        }
    }
}

pub fn asr_choice(code: Option<&str>) -> Option<AsrChoice> {
    match code.unwrap_or("2b") {
        "2b" => Some(AsrChoice::Cohere2B),
        "nano" => Some(AsrChoice::CohereNano),
        _ => None,
    }
}

/// Whether a `mode` needs translations.
pub fn translates(mode: Option<&str>) -> Option<bool> {
    match mode.unwrap_or("bilingual") {
        "bilingual" | "translation" => Some(true),
        "original" => Some(false),
        _ => None,
    }
}

type Ensure = dyn Fn(Model, &AtomicBool, &Report<'_>) -> anyhow::Result<()> + Send + Sync;

/// What is installed and how to fetch it; faked in tests.
#[derive(Clone)]
pub struct Models {
    pub ready: Arc<dyn Fn(Model) -> bool + Send + Sync>,
    pub ensure: Arc<Ensure>,
}

impl Models {
    pub fn installed() -> Self {
        Self {
            ready: Arc::new(|model| match model {
                Model::Asr(a) => tr_core::cached_asr(a).is_some(),
                Model::Mt => tr_core::cached_mt().is_some(),
            }),
            ensure: Arc::new(|model, cancel, report| {
                match model {
                    Model::Asr(a) => tr_core::ensure_asr(a, cancel, report),
                    Model::Mt => tr_core::ensure_mt(cancel, report),
                }
                .map(drop)
            }),
        }
    }
}

pub enum Progress {
    Bytes(u64),
    Done(anyhow::Result<()>),
}

struct Active {
    id: u64,
    /// What the popup asked for, and the part of it being downloaded.
    wanted: Vec<Model>,
    missing: Vec<Model>,
    cancel: Arc<AtomicBool>,
    done: u64,
    total: u64,
    thread: Option<thread::JoinHandle<()>>,
}

pub struct Downloads {
    models: Models,
    events: Sender<Event>,
    active: Option<Active>,
    next_id: u64,
}

impl Downloads {
    pub fn new(models: Models, events: Sender<Event>) -> Self {
        Self {
            models,
            events,
            active: None,
            next_id: 0,
        }
    }

    pub fn active(&self) -> bool {
        self.active.is_some()
    }

    fn reply(&self, state: &'static str, wanted: &[Model]) -> Outgoing {
        let progress = self
            .active
            .as_ref()
            .filter(|_| state == "downloading")
            .map(|a| (a.done, a.total));
        Outgoing::Models {
            state,
            items: wanted
                .iter()
                .map(|&m| m.item((self.models.ready)(m)))
                .collect(),
            done_bytes: progress.map(|p| p.0),
            total_bytes: progress.map(|p| p.1),
            code: None,
            need_bytes: None,
            free_bytes: None,
        }
    }

    fn status(&self, wanted: &[Model]) -> Outgoing {
        let missing: Vec<Model> = wanted
            .iter()
            .copied()
            .filter(|&m| !(self.models.ready)(m))
            .collect();
        let downloading = self
            .active
            .as_ref()
            .is_some_and(|a| missing.iter().any(|m| a.missing.contains(m)));
        let state = if downloading {
            "downloading"
        } else if missing.is_empty() {
            "ready"
        } else {
            "missing"
        };
        self.reply(state, wanted)
    }

    fn failed(&self, wanted: &[Model], error: &anyhow::Error) -> Outgoing {
        let mut reply = self.reply("failed", wanted);
        if let Outgoing::Models {
            code,
            need_bytes,
            free_bytes,
            ..
        } = &mut reply
        {
            *code = Some(match error.downcast_ref::<ModelError>() {
                Some(ModelError::Cancelled) => "CANCELLED",
                Some(&ModelError::DiskFull {
                    need_bytes: need,
                    free_bytes: free,
                }) => {
                    (*need_bytes, *free_bytes) = (Some(need), Some(free));
                    "DISK_FULL"
                }
                Some(ModelError::Offline(_)) => "OFFLINE",
                Some(ModelError::Checksum(_)) => "CHECKSUM",
                None => "DOWNLOAD_FAILED",
            });
        }
        reply
    }

    /// Cancels and joins, so that curl is gone when this returns.
    fn stop(&mut self) -> Option<Vec<Model>> {
        let mut active = self.active.take()?;
        active.cancel.store(true, Ordering::Relaxed);
        if let Some(thread) = active.thread.take() {
            let _ = thread.join();
        }
        Some(active.wanted)
    }

    /// `None`: not a valid request.
    pub fn request(
        &mut self,
        action: &str,
        asr: Option<&str>,
        mode: Option<&str>,
    ) -> Option<Outgoing> {
        let mut wanted = vec![Model::Asr(asr_choice(asr)?)];
        if translates(mode)? {
            wanted.push(Model::Mt);
        }
        match action {
            "status" => Some(self.status(&wanted)),
            "download" => Some(self.download(wanted)),
            "cancel" => Some(match self.stop() {
                Some(_) => self.failed(&wanted, &ModelError::Cancelled.into()),
                None => self.status(&wanted),
            }),
            _ => None,
        }
    }

    fn download(&mut self, wanted: Vec<Model>) -> Outgoing {
        let missing: Vec<Model> = wanted
            .iter()
            .copied()
            .filter(|&m| !(self.models.ready)(m))
            .collect();
        let running = self.active.as_ref().is_some_and(|a| a.missing == missing);
        if missing.is_empty() || running {
            return self.status(&wanted);
        }
        // The latest click wins.
        self.stop();
        self.next_id += 1;
        let id = self.next_id;
        let cancel = Arc::new(AtomicBool::new(false));
        let total = missing.iter().map(|m| m.item(false).bytes).sum();
        let (ensure, events) = (self.models.ensure.clone(), self.events.clone());
        let (list, stop) = (missing.clone(), cancel.clone());
        let thread = thread::spawn(move || {
            let before = AtomicU64::new(0);
            // The reply to `download` counts as the first one.
            let sent = Mutex::new(Instant::now());
            let result = list.iter().try_for_each(|&model| {
                let bytes = model.item(false).bytes;
                ensure(model, &stop, &|_, p| {
                    let mut sent = sent.lock().unwrap_or_else(|e| e.into_inner());
                    if sent.elapsed() >= PROGRESS_EVERY {
                        *sent = Instant::now();
                        let part = (f64::from(p.clamp(0.0, 1.0)) * bytes as f64) as u64;
                        let done = before.load(Ordering::Relaxed) + part;
                        let _ = events.send(Event::Download(id, Progress::Bytes(done)));
                    }
                })?;
                before.fetch_add(bytes, Ordering::Relaxed);
                Ok(())
            });
            let _ = events.send(Event::Download(id, Progress::Done(result)));
        });
        self.active = Some(Active {
            id,
            wanted: wanted.clone(),
            missing,
            cancel,
            done: 0,
            total,
            thread: Some(thread),
        });
        self.reply("downloading", &wanted)
    }

    /// News from the download thread; a replaced download is ignored.
    pub fn progress(&mut self, id: u64, progress: Progress) -> Option<Outgoing> {
        let active = self.active.as_mut().filter(|a| a.id == id)?;
        match progress {
            Progress::Bytes(done) => {
                active.done = done;
                let wanted = active.wanted.clone();
                Some(self.reply("downloading", &wanted))
            }
            Progress::Done(result) => {
                let wanted = self.stop()?;
                Some(match result {
                    Ok(()) => self.status(&wanted),
                    Err(error) => {
                        let reply = self.failed(&wanted, &error);
                        // The error text can quote the URL.
                        if let Outgoing::Models {
                            code: Some(code), ..
                        } = &reply
                        {
                            eprintln!("download failed: {code}");
                        }
                        reply
                    }
                })
            }
        }
    }
}

impl Drop for Downloads {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{self, Receiver};

    use serde_json::{Value, json};

    use super::*;

    type Script = fn(&AtomicBool, &Report<'_>) -> anyhow::Result<()>;

    /// Nothing but what `script` "downloads" successfully is installed.
    fn downloads(script: Script) -> (Downloads, Receiver<Event>) {
        let (tx, rx) = mpsc::channel();
        let have: Arc<Mutex<Vec<Model>>> = Arc::default();
        let installed = have.clone();
        let models = Models {
            ready: Arc::new(move |m| installed.lock().unwrap().contains(&m)),
            ensure: Arc::new(move |model, cancel, report| {
                script(cancel, report)?;
                have.lock().unwrap().push(model);
                Ok(())
            }),
        };
        (Downloads::new(models, tx), rx)
    }

    fn value(reply: Outgoing) -> Value {
        serde_json::to_value(reply).unwrap()
    }

    fn ask(d: &mut Downloads, action: &str) -> Value {
        value(d.request(action, Some("2b"), None).unwrap())
    }

    fn drain(d: &mut Downloads, rx: &Receiver<Event>) -> Vec<Value> {
        let mut got = Vec::new();
        while d.active() {
            if let Event::Download(id, p) = rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                got.extend(d.progress(id, p).map(value));
            }
        }
        got
    }

    #[test]
    fn missing_downloading_progress_ready() {
        let (mut d, rx) = downloads(|_, report| {
            thread::sleep(Duration::from_millis(550));
            // Both reports fall in the same half second: one message.
            report("x", 0.5);
            report("x", 0.6);
            Ok(())
        });
        let status = ask(&mut d, "status");
        assert_eq!(status["state"], "missing");
        assert_eq!(
            status["items"][1],
            json!({"id":"mt","name":"Hy-MT3 1.8B","bytes":1_908_528_448u64,"ready":false})
        );
        assert!(status.get("doneBytes").is_none());

        let total = AsrChoice::Cohere2B.bytes() + tr_core::DEFAULT_MT_BYTES;
        let started = ask(&mut d, "download");
        assert_eq!(started["state"], "downloading");
        assert_eq!(
            (&started["doneBytes"], &started["totalBytes"]),
            (&json!(0), &json!(total))
        );
        assert_eq!(ask(&mut d, "download")["state"], "downloading");

        let got = drain(&mut d, &rx);
        let states: Vec<&str> = got.iter().map(|r| r["state"].as_str().unwrap()).collect();
        assert_eq!(states, ["downloading", "downloading", "ready"]);
        assert_eq!(got[0]["doneBytes"], json!(AsrChoice::Cohere2B.bytes() / 2));
        assert_eq!(got[2]["items"][0]["ready"], true);
        assert_eq!(ask(&mut d, "cancel")["state"], "ready");
    }

    #[test]
    fn cancel_and_failures() {
        let (mut d, _rx) = downloads(|cancel, _| {
            while !cancel.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(5));
            }
            Err(ModelError::Cancelled.into())
        });
        ask(&mut d, "download");
        // Nano is a different set: it is not what is downloading.
        let nano = value(d.request("status", Some("nano"), Some("original")).unwrap());
        assert_eq!(nano["state"], "missing");
        assert_eq!(nano["items"][0]["id"], "nano");
        let cancelled = ask(&mut d, "cancel");
        assert_eq!(
            (&cancelled["state"], &cancelled["code"]),
            (&json!("failed"), &json!("CANCELLED"))
        );
        assert!(!d.active());

        let cases: [(Script, &str); 4] = [
            (
                |_, _| {
                    Err(ModelError::DiskFull {
                        need_bytes: 9,
                        free_bytes: 1,
                    }
                    .into())
                },
                "DISK_FULL",
            ),
            (
                |_, _| Err(ModelError::Offline("x".into()).into()),
                "OFFLINE",
            ),
            (
                |_, _| Err(ModelError::Checksum("x".into()).into()),
                "CHECKSUM",
            ),
            (|_, _| anyhow::bail!("404"), "DOWNLOAD_FAILED"),
        ];
        for (script, code) in cases {
            let (mut d, rx) = downloads(script);
            ask(&mut d, "download");
            let got = drain(&mut d, &rx);
            assert_eq!(got.last().unwrap()["code"], code);
            if code == "DISK_FULL" {
                assert_eq!(got[0]["needBytes"], 9);
                assert_eq!(got[0]["freeBytes"], 1);
            }
        }
    }

    #[test]
    fn choices() {
        assert_eq!(asr_choice(Some("nano")), Some(AsrChoice::CohereNano));
        assert_eq!(asr_choice(None), Some(AsrChoice::Cohere2B));
        assert_eq!(asr_choice(Some("x")), None);
        assert_eq!(translates(Some("original")), Some(false));
        assert_eq!(translates(None), Some(true));
        let (mut d, _rx) = downloads(|_, _| Ok(()));
        assert!(d.request("wipe", None, None).is_none());
    }
}
