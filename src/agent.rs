use crate::device_tls;
use crate::identity::DeviceIdentity;
use crate::protocol::{AuthenticatedRequest, BundleInfo, Request, Response, StatusResponse};
use crate::runner::ProcessRunner;
use crate::tls::{self, ServerStream, TlsFiles};
use crate::trust::TrustStore;
use crate::workload::{AgentManifest, MAX_REPLICAS, WorkloadSpec};
use crate::{Action, ObservedWorkload, plan};
use rustls::ServerConfig;
use std::io::{self, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use crate::metrics::Sampler;

struct UploadJob {
    stream: ServerStream,
    bundle: BundleInfo,
}

//keep app state seperate.
struct ManagedWorkload {
    spec: WorkloadSpec,
    runner: ProcessRunner,
    retry_at: Instant,
}

impl ManagedWorkload {
    fn new(spec: WorkloadSpec) -> Self {
        Self { spec, runner: ProcessRunner::new(), retry_at: Instant::now() }
    }

    fn tick(&mut self, keep_alive: &AtomicBool) {
        let count = self.runner.running_count();
        let observed = ObservedWorkload {
            name: self.spec.name.clone(),
            running: u32::try_from(count).expect("process count exceeds u32"),
        };
        let actions = plan(&self.spec, &observed);

        for action in actions {
            if !keep_alive.load(Ordering::SeqCst) {
                break;
            }

            match action {
                Action::Start { workload_name } => {
                    if Instant::now() < self.retry_at {
                        break;
                    }

                    println!("Starting workload: {}", workload_name);
                    if let Err(error) = self.runner.start(&self.spec) {
                        eprintln!("Failed to start {}: {}", workload_name, error);
                        self.retry_at = Instant::now() + Duration::from_secs(5);
                        break;
                    }
                }
                Action::Stop { workload_name } => {
                    println!("Stopping one copy of {}", workload_name);
                    self.runner.stop_one();
                }
            }
        }
    }

    fn status(&mut self) -> StatusResponse {
        StatusResponse{workload_name: Some(self.spec.name.clone()), desired: self.spec.replicas, running: self.runner.running_count(), metrics: None}
    }

    fn stop(&mut self) -> StatusResponse {
        self.spec.replicas = 0;
        self.runner.stop_all();
        self.status()
    }

    fn scale(&mut self, replicas: u32) -> Result<StatusResponse, String> {
        if replicas > MAX_REPLICAS {
            return Err(format!("Replica count cannot exceed {}", MAX_REPLICAS));
        }
        self.spec.replicas = replicas;
        Ok(self.status())
    }
}

pub fn allow_connection(address: &str, desired: AgentManifest, files: &TlsFiles, allow_remote: bool) -> io::Result<()> {
    let config = Arc::new(tls::server_config(files)?);
    serve(address, desired, config, allow_remote, None)
}

pub fn allow_device_connection(address: &str, desired: AgentManifest, identity: &DeviceIdentity, store: &TrustStore, allow_remote: bool) -> io::Result<()> {
    let config = Arc::new(device_tls::server_config(identity, store)?);
    serve(address, desired, config, allow_remote, None)
}

fn serve(address: &str, desired: AgentManifest, config: Arc<ServerConfig>, allow_remote: bool, upload_directory: Option<PathBuf>) -> io::Result<()> {
    let expected_token = std::env::var("FLEET_TOKEN")
        .map_err(|_| io::Error::other("Your FLEET_TOKEN is not set"))?;

    desired.validate().map_err(io::Error::other)?;

    if expected_token.trim().is_empty() {
        return Err(io::Error::other("Your FLEET_TOKEN is blank"));
    }

    let listen_address: std::net::SocketAddr = address.parse().map_err(io::Error::other)?;

    if listen_address.ip().is_unspecified() {
        return Err(io::Error::other(
            "Please use a specific IP address, not 0.0.0.0 or ::",
        ));
    }

    if !listen_address.ip().is_loopback() && !allow_remote {
        return Err(io::Error::other("Remote addresses require --allow-remote"));
    }

    let listener = TcpListener::bind(listen_address)?;
    listener.set_nonblocking(true)?;
    let keep_alive = Arc::new(AtomicBool::new(true));
    let handler_keep_alive = Arc::clone(&keep_alive);
    ctrlc::set_handler(move || handler_keep_alive.store(false, Ordering::SeqCst))
        .map_err(io::Error::other)?;
    println!("Listening on: {}", address);
    println!("Agent workload: {:?}", desired);

    let mut workloads: Vec<ManagedWorkload> = Vec::new();

    for spec in desired.workloads {
        workloads.push(ManagedWorkload::new(spec));
    }

    let mut sampler = Sampler::new();

    let (upload_sender, upload_worker) = match upload_directory {
        Some(directory) => {
            let (sender, worker) = start_upload_worker(directory)?;
            (Some(sender), Some(worker))
        }
        None => (None, None),
    };

    while keep_alive.load(Ordering::SeqCst) {
        for workload in &mut workloads {
            workload.tick(&keep_alive);
        }
        match listener.accept() {
            Ok((stream, peer_address)) => {
                println!("Connected: {}", peer_address);
                let result = tls::accept(stream, Arc::clone(&config)).and_then(|stream| {
                    dispatch_client(stream, &mut workloads, &expected_token, &mut sampler, upload_sender.as_ref())
                });
                if let Err(e) = result {
                    eprintln!("error handling client {}: {}", peer_address, e);
                }
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                // no client yet
            }
            Err(e) => {
                eprintln!("connection failed: {}", e);
            }
        }
        // pause so we do not waste cpu
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    drop(upload_sender);
    for workload in &mut workloads {
        workload.runner.stop_all();
    }
    if let Some(worker) = upload_worker {
        worker.join().map_err(|_| io::Error::other("Upload worker panicked"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;

fn send_reply(writer: &mut ServerStream, reply: &Response) -> io::Result<()> {
    let json = serde_json::to_string(reply)?;
    writer.write_all(json.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

fn close_stream(stream: &mut ServerStream) {
    stream.conn.send_close_notify();
    let _ = stream.flush();
}

fn dispatch_client(mut stream: ServerStream, workloads: &mut [ManagedWorkload], expected_token: &str, sampler: &mut Sampler, upload_sender: Option<&mpsc::SyncSender<UploadJob>>) -> io::Result<()> {
    let result = handle_client(&mut stream, workloads, expected_token, sampler);
    if let Ok(Some(bundle)) = result {
        let message = match upload_sender {
            Some(sender) => match sender.try_send(UploadJob { stream, bundle }) {
                Ok(()) => return Ok(()),
                Err(mpsc::TrySendError::Full(job)) => {
                    stream = job.stream;
                    "Upload queue is full"
                }
                Err(mpsc::TrySendError::Disconnected(job)) => {
                    stream = job.stream;
                    "Upload worker is unavailable"
                }
            },
            None => "Upload is not connected yet",
        };
        let result = send_reply(&mut stream, &Response::Error { message: message.into() });
        close_stream(&mut stream);
        return result;
    }
    close_stream(&mut stream);
    result.map(|_| ())
}

fn handle_upload(stream: &mut ServerStream, bundle: &BundleInfo, directory: &Path) -> io::Result<()> {
    if let Err(error) = crate::deploy::validate_bundle_info(bundle) {
        let reply = Response::Error { message: error.to_string() };
        return send_reply(stream, &reply);
    }

    send_reply(stream, &Response::UploadReady)?;
    let reply = match crate::deploy::receive_bundle(stream, bundle, directory) {
        Ok(_) => Response::Uploaded { sha256: bundle.sha256.clone() },
        Err(error) => Response::Error { message: error.to_string() },
    };
    send_reply(stream, &reply)
}

fn start_upload_worker(directory: PathBuf) -> io::Result<(mpsc::SyncSender<UploadJob>, JoinHandle<()>)> {
    let (sender, receiver) = mpsc::sync_channel::<UploadJob>(1);
    let worker = std::thread::Builder::new().spawn(move || {
        while let Ok(mut job) = receiver.recv() {
            if let Err(error) = handle_upload(&mut job.stream, &job.bundle, &directory) {
                eprintln!("Upload failed: {error}");
            }
            close_stream(&mut job.stream);
        }
    })?;
    Ok((sender, worker))
}

fn list_apps(workloads: &mut [ManagedWorkload], sampler: &mut Sampler) -> Response {
    let mut apps = Vec::new();
    for workload in workloads {
        let mut status = workload.status();
        status.metrics = Some(sampler.sample());
        apps.push(status);
    }
    Response::Apps { apps }
}

fn log_reply(runner: &ProcessRunner, after_id: u64) -> io::Result<Response> {
    let mut entries = Vec::new();
    // count the reply wrapper and final newline too
    let mut bytes = serde_json::to_vec(&Response::Logs { entries: Vec::new() })?.len() + 1;
    for mut entry in runner.logs_after(after_id) {
        let mut size = serde_json::to_vec(&entry)?.len();
        let comma = usize::from(!entries.is_empty());
        if bytes + comma + size > tls::MAX_MESSAGE_BYTES as usize && !entries.is_empty() {
            break;
        }
        // shorten only this copy if one line cannot fit
        while bytes + size > tls::MAX_MESSAGE_BYTES as usize {
            let mut end = entry.text.len() / 2;
            while !entry.text.is_char_boundary(end) {
                end -= 1;
            }
            if end == 0 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "Log entry cannot fit in a reply"));
            }
            entry.text.truncate(end);
            entry.text.push_str(" [truncated]");
            size = serde_json::to_vec(&entry)?.len();
        }
        bytes += comma + size;
        entries.push(entry);
    }
    Ok(Response::Logs { entries })
}

fn handle_client(stream: &mut ServerStream, workloads: &mut [ManagedWorkload], expected_token: &str, sampler: &mut Sampler) -> io::Result<Option<BundleInfo>> {
    let input = tls::read_message(stream)?;
    let authenticated = match serde_json::from_str::<AuthenticatedRequest>(&input) {
        Ok(request) => request,
        Err(_) => {
            let reply = Response::Error {
                message: String::from("Invalid request"),
            };
            return send_reply(stream, &reply).map(|_| None);
        }
    };

    if authenticated.token.as_bytes().ct_eq(expected_token.as_bytes()).unwrap_u8() == 0 {
        let reply = Response::Error {
            message: String::from("Authentication failed"),
        };
        return send_reply(stream, &reply).map(|_| None);
    }

    let request = match authenticated.request {
        Request::Upload { bundle } => return Ok(Some(bundle)),
        Request::ListApps => {
            let reply = list_apps(workloads, sampler);
            return send_reply(stream, &reply).map(|_| None);
        }
        request => request,
    };

    let requested_name = match &request {
        Request::StatusApp { workload_name }
        | Request::StopApp { workload_name }
        | Request::LogsApp { workload_name, .. }
        | Request::ScaleApp { workload_name, .. } => Some(workload_name.as_str()),
        _ => None,
    };

    let workload = if let Some(name) = requested_name {
        match workloads.iter_mut().find(|app| app.spec.name == name) {
            Some(app) => app,
            None => {
                let reply = Response::Error {
                    message: format!("Unknown app: {}", name),
                };
                return send_reply(stream, &reply).map(|_| None);
            }
        }
    } else {
        if workloads.len() != 1 {
            let reply = Response::Error {
                message: String::from("Choose an app before sending commands"),
            };
            return send_reply(stream, &reply).map(|_| None);
        }
        &mut workloads[0]
    };

    let mut reply = match request {
        Request::ListApps | Request::Upload { .. } => unreachable!("requests without an app are handled above"),
        Request::LogsApp { after_id, .. } => log_reply(&workload.runner, after_id)?,
        Request::Status | Request::StatusApp { .. } => Response::Status { status: workload.status() },
        Request::Stop | Request::StopApp { .. } => Response::Status { status: workload.stop() },
        Request::Scale { replicas } | Request::ScaleApp { replicas, .. } => match workload.scale(replicas) {
            Ok(status) => Response::Status { status },
            Err(message) => Response::Error { message },
        },
    };
    if let Response::Status { status } = &mut reply {
        status.metrics = Some(sampler.sample());
    }
    send_reply(stream, &reply)?;

    Ok(None)
}
