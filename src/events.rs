use serde::Serialize;
use std::cell::Cell;
use std::io::{self, Write};

#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub(crate) enum Event<'a> {
    Started,
    Destination {
        destination: &'a str,
    },
    Phase {
        phase: &'static str,
    },
    Output {
        #[serde(skip_serializing_if = "Option::is_none")]
        stream: Option<&'static str>,
        encoding: &'static str,
        data: &'a str,
    },
    Artifact {
        path: &'a str,
        status: ArtifactStatus,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<&'a str>,
    },
    Port {
        local_host: &'static str,
        local_port: u16,
        remote_port: u16,
    },
    Finished {
        outcome: &'static str,
        exit_code: i32,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<&'a str>,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ArtifactStatus {
    Copied,
    Retained,
    FetchFailed,
    CopyFailed,
    RetentionFailed,
}

#[derive(Default)]
pub(crate) struct Events {
    failed: Cell<bool>,
}

impl Events {
    pub(crate) fn emit(&self, run_id: &str, event: Event<'_>) {
        if self.failed.get() {
            return;
        }
        #[derive(Serialize)]
        struct Record<'a> {
            version: u8,
            run_id: &'a str,
            #[serde(flatten)]
            event: Event<'a>,
        }
        let result =
            serde_json::to_vec(&Record { version: 1, run_id, event }).map_err(io::Error::other).and_then(|mut line| {
                line.push(b'\n');
                let mut out = io::stdout().lock();
                out.write_all(&line)?;
                out.flush()
            });
        if let Err(e) = result {
            self.failed.set(true);
            if e.kind() != io::ErrorKind::BrokenPipe {
                eprintln!("offload: cannot write run events: {e}");
            }
        }
    }

    pub(crate) fn output(&self, run_id: &str, stream: Option<&'static str>, bytes: &[u8]) {
        match std::str::from_utf8(bytes) {
            Ok(data) => self.emit(run_id, Event::Output { stream, encoding: "utf8", data }),
            Err(_) => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                let data: String = bytes
                    .iter()
                    .flat_map(|&byte| [HEX[usize::from(byte >> 4)], HEX[usize::from(byte & 15)]])
                    .map(char::from)
                    .collect();
                self.emit(run_id, Event::Output { stream, encoding: "hex", data: &data });
            }
        }
    }
}
