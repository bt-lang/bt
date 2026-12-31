use crate::app::resource::ResourceSource;
use crate::compiler::Compiler;
use crate::error::BtError;
use crate::lexer::{tokenize, Token};
use crate::parser::{Parser, Statement};
use crate::path as bt_path;
use crate::source::{analyze_source, SourceMode};
use crate::value::Value;
use crate::vm::Vm;
use indexmap::IndexMap;
use serde_json::{Number as JsonNumber, Value as JsonValue};
use std::cell::RefCell;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

/// Maximum capacity of the App VM call queue.
const APP_VM_QUEUE_LIMIT: usize = 128;
/// Fixed stack size for the long-lived desktop VM worker, sized for worst-case large-object serialization and deeply nested script calls.
const APP_VM_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

/// Thread handle for the desktop app's long-lived VM.
///
/// The VM uses `Rc<RefCell<_>>` internally to preserve script object reference semantics, so it
/// cannot be stored directly in Tauri `State`. Pinning it to one worker thread lets frontend calls
/// enter serially through a channel, preserving persistent state without adding thread-safe
/// containers to the VM's hot path.
#[derive(Clone)]
pub struct AppVmHandle {
    /// Shared handle to the long-lived VM worker.
    worker: Arc<AppVmWorker>,
    /// Temporary project directory materialized for the VM in Bundle mode.
    #[allow(dead_code)]
    temp_dir: Option<Arc<AppVmTempDir>>,
}

impl std::fmt::Debug for AppVmHandle {
    /// Emits concise debug output without exposing channel internals.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppVmHandle").finish_non_exhaustive()
    }
}

/// State for the long-lived VM worker.
struct AppVmWorker {
    /// Call channel to the long-lived VM worker; cleared on shutdown to wake the VM thread.
    calls: Mutex<Option<SyncSender<AppVmRequest>>>,
    /// VM worker handle; joined on shutdown so VM resources are released first.
    thread: Mutex<Option<thread::JoinHandle<()>>>,
}

impl AppVmWorker {
    /// Closes the VM call channel and waits for the worker to release VM resources.
    fn shutdown(&self) {
        if let Ok(mut calls) = self.calls.lock() {
            calls.take();
        }
        if let Ok(mut thread) = self.thread.lock() {
            if let Some(handle) = thread.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for AppVmWorker {
    /// Shuts down the worker synchronously when the last VM handle is dropped.
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Validate the whole batch before the first side effect. Descriptors borrow
/// the incoming message, including repeated strings and nested row arrays.
fn batch_calls(payload: &JsonValue) -> Result<Vec<(&str, &[JsonValue])>, String> {
    let calls = payload
        .as_array()
        .filter(|v| (1..=128).contains(&v.len()))
        .ok_or("bt.call_batch() requires an array of 1 to 128 calls")?;
    let mut validated = Vec::with_capacity(calls.len());
    for (index, call) in calls.iter().enumerate() {
        let name = call
            .get("name")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| format!("Missing function name at batch index {index}"))?;
        let args = match call.get("args") {
            None => &[][..],
            Some(JsonValue::Array(args)) => args.as_slice(),
            _ => return Err(format!("Expected an argument array at batch index {index}")),
        };
        validated.push((name, args));
    }
    Ok(validated)
}

/// Process one request on the VM worker with the original WebView payload alive.
/// Each batch is one queue item. Earlier side effects survive a later failure.
pub(super) fn run_request(vm: &mut Vm, body: &JsonValue, batch: bool) -> Result<String, String> {
    if !batch {
        return match (body["name"].as_str(), body.get("args")) {
            (Some(name), Some(args)) => call_vm(vm, name, positional_args(args)),
            _ => Err("bt.call() requires a function name and arguments".to_string()),
        };
    }
    let calls = batch_calls(&body["calls"])?;
    let mut out = String::with_capacity(2 + calls.len() * 8);
    out.push('[');
    for (index, (name, args)) in calls.into_iter().enumerate() {
        if index > 0 {
            vm.drain_timer_events();
            vm.drain_task_events();
            out.push(',');
        }
        let item = call_vm(vm, name, args)
            .map_err(|err| format!("BT batch index {index} ({name}): {err}"))?;
        out.push_str(&item);
    }
    out.push(']');
    Ok(out)
}

/// A single allocation owns the request and its reply. The worker supplies the
/// non-Send VM by reference. A rejected request receives only the queue error.
type AppVmRequest = Box<dyn FnOnce(Result<&mut Vm, &'static str>) + Send>;

/// Reject abandoned requests even if the worker unexpectedly exits.
struct VmReply<F: FnOnce(Result<String, String>)> {
    /// Taken before invocation, so success, failure and drop are mutually exclusive.
    complete: Option<F>,
}

impl<F: FnOnce(Result<String, String>)> VmReply<F> {
    /// Deliver the result exactly once, without holding the queue lock.
    fn send(mut self, result: Result<String, String>) {
        if let Some(reply) = self.complete.take() {
            reply(result);
        }
    }
}

impl<F: FnOnce(Result<String, String>)> Drop for VmReply<F> {
    /// A worker failure must not leave queued frontend promises pending forever.
    fn drop(&mut self) {
        if let Some(reply) = self.complete.take() {
            reply(Err("BT VM did not return a call result".into()));
        }
    }
}

/// Initialization checkpoint shared by directory and packaged applications.
#[derive(Debug)]
pub(super) struct AppVmStartup {
    /// Own the worker and its temporary native files even if startup is abandoned.
    handle: AppVmHandle,
    /// First document access must observe top-level effects or a startup error.
    initialized: Receiver<Result<(), String>>,
}

impl AppVmStartup {
    /// Commit the initialized handle only after main.bt has finished successfully.
    pub(super) fn wait(self) -> Result<AppVmHandle, BtError> {
        self.initialized
            .recv()
            .map_err(|_| {
                BtError::Runtime(
                    "BT VM worker did not return an initialization result after startup".into(),
                )
            })?
            .map_err(BtError::Runtime)?;
        Ok(self.handle)
    }
}

/// Keep-alive handle for the App VM's temporary project directory.
struct AppVmTempDir {
    /// Temporary directory containing materialized Bundle resources.
    path: PathBuf,
}

impl Drop for AppVmTempDir {
    /// Removes the temporary directory when the VM handle is dropped.
    fn drop(&mut self) {
        release_vm_root(&self.path);
    }
}

impl AppVmHandle {
    /// Enqueue in WebView arrival order. The result callback posts directly to Tauri
    /// from the VM worker and never waits for a JavaScript acknowledgement.
    pub(super) fn enqueue(
        &self,
        run: impl FnOnce(&mut Vm) -> Result<String, String> + Send + 'static,
        complete: impl FnOnce(Result<String, String>) + Send + 'static,
    ) {
        let reply = VmReply {
            complete: Some(complete),
        };
        let request: AppVmRequest = Box::new(move |vm| {
            let result = vm.map_err(str::to_owned).and_then(run);
            reply.send(result);
        });
        let result = match self.worker.calls.lock() {
            Ok(channel) => match channel.as_ref() {
                Some(sender) => sender.try_send(request),
                None => Err(TrySendError::Disconnected(request)),
            },
            Err(_) => Err(TrySendError::Disconnected(request)),
        };
        match result {
            Ok(()) => {}
            Err(TrySendError::Full(request)) => {
                request(Err("BT VM call queue is full; please try again later"))
            }
            Err(TrySendError::Disconnected(request)) => request(Err("BT VM worker has exited")),
        }
    }

    /// Observe a complete round trip from a synchronous unit test.
    #[cfg(test)]
    fn call(&self, name: String, args: JsonValue) -> Result<JsonValue, String> {
        let (reply, result) = mpsc::channel();
        self.enqueue(
            move |vm| call_vm(vm, &name, positional_args(&args)),
            move |outcome| {
                let _ = reply.send(outcome);
            },
        );
        let json = result.recv().map_err(|err| err.to_string())??;
        serde_json::from_str(&json).map_err(|err| err.to_string())
    }

    /// Shuts down the long-lived VM and waits for managed processes, timers, and temporary directories to be dropped.
    pub fn shutdown(&self) {
        self.worker.shutdown();
    }
}

/// Starts a long-lived BT VM when `app.main` is configured in app.json.
pub(super) fn begin_app_vm(
    resource: &ResourceSource,
    project_dir: &Path,
    main: Option<&str>,
) -> Result<Option<AppVmStartup>, BtError> {
    let Some(main) = main.map(str::trim).filter(|path| !path.is_empty()) else {
        return Ok(None);
    };

    let mut prepared = prepare_app_vm_project(resource, project_dir)?;
    let source_path = prepared.root.join(main);
    let source = resource.read_string(main)?;
    let base_dir = main_base_dir(&prepared.root, main);
    let project_root = prepared.root.clone();
    let source_name = bt_path::path_text(&source_path);
    let temp_dir = prepared
        .temp_dir
        .take()
        .map(|path| Arc::new(AppVmTempDir { path }));
    let (calls, requests) = mpsc::sync_channel(APP_VM_QUEUE_LIMIT);
    let (ready, initialized) = mpsc::channel();

    let worker_thread = thread::Builder::new()
        .name("bt-app-vm".to_string())
        .stack_size(APP_VM_THREAD_STACK_BYTES)
        .spawn(move || {
            let mut vm = match init_vm_from_main(&source_name, &source, base_dir, project_root) {
                Ok(vm) => {
                    let _ = ready.send(Ok(()));
                    vm
                }
                Err(err) => {
                    let _ = ready.send(Err(err.to_string()));
                    return;
                }
            };
            run_vm_loop(&mut vm, requests);
        })
        .map_err(|err| BtError::Runtime(format!("Failed to create BT VM worker: {}", err)))?;

    Ok(Some(AppVmStartup {
        handle: AppVmHandle {
            worker: Arc::new(AppVmWorker {
                calls: Mutex::new(Some(calls)),
                thread: Mutex::new(Some(worker_thread)),
            }),
            temp_dir,
        },
        initialized,
    }))
}

/// Prepared App VM project directory.
struct PreparedAppVmProject {
    /// Project root used by the App VM.
    root: PathBuf,
    /// Temporary directory materialized in Bundle mode.
    temp_dir: Option<PathBuf>,
}

impl Drop for PreparedAppVmProject {
    /// Cleans up a temporary directory not yet transferred to the VM handle if preparation fails.
    fn drop(&mut self) {
        if let Some(path) = &self.temp_dir {
            release_vm_root(path);
        }
    }
}

/// Prepares a filesystem-accessible project directory for the long-lived App VM.
fn prepare_app_vm_project(
    resource: &ResourceSource,
    project_dir: &Path,
) -> Result<PreparedAppVmProject, BtError> {
    match resource {
        ResourceSource::Directory(path) => Ok(PreparedAppVmProject {
            root: path
                .canonicalize()
                .unwrap_or_else(|_| project_dir.to_path_buf()),
            temp_dir: None,
        }),
        ResourceSource::Btr(package) => {
            let temp_dir = create_app_vm_temp_dir()?;
            let prepared = PreparedAppVmProject {
                root: temp_dir.clone(),
                temp_dir: Some(temp_dir),
            };
            // Native components and extension discovery still require physical paths.
            // The app's scripts, HTML, JS, and other static assets stay in the archive.
            for name in package.resource_names() {
                if !name.starts_with("extension/")
                    && !name.starts_with("extensions/")
                    && !matches!(
                        Path::new(name).extension().and_then(|s| s.to_str()),
                        Some("bts" | "dll" | "so" | "dylib")
                    )
                {
                    continue;
                }
                validate_materialized_path(name)?;
                let output = prepared.root.join(name);
                if let Some(parent) = output.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(output, package.read(name)?)?;
            }
            bt_path::PACKAGE_ROOTS
                .get_or_init(Default::default)
                .write()
                .map_err(|_| BtError::Runtime("Desktop resource registry unavailable".into()))?
                .insert(prepared.root.clone(), Arc::new(package.clone()));
            Ok(prepared)
        }
        ResourceSource::Embedded(_) => Err(BtError::Config(
            "the built-in setup page does not support app.main".to_string(),
        )),
    }
}

/// Release the package view and any native files even after a failed VM startup.
fn release_vm_root(root: &Path) {
    if let Some(registry) = bt_path::PACKAGE_ROOTS.get() {
        if let Ok(mut roots) = registry.write() {
            roots.remove(root);
        }
    }
    let _ = fs::remove_dir_all(root);
}

/// Creates a dedicated temporary project directory for the App VM.
fn create_app_vm_temp_dir() -> Result<PathBuf, BtError> {
    let base = std::env::temp_dir();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    for index in 0..100u32 {
        let dir = base.join(format!(
            "bt-app-vm-{}-{}",
            std::process::id(),
            stamp + index as u128
        ));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(BtError::Io(err)),
        }
    }
    Err(BtError::Runtime(
        "failed to create App VM temporary directory".to_string(),
    ))
}

/// Ensures a materialization path remains a safe relative path within the Bundle.
fn validate_materialized_path(path: &str) -> Result<(), BtError> {
    let path = Path::new(path);
    if path.is_absolute() {
        return Err(BtError::Bundle(format!(
            "Bundle materialization rejects absolute path: {}",
            path.display()
        )));
    }
    for component in path.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::Prefix(_) | Component::RootDir => {
                return Err(BtError::Bundle(format!(
                    "Bundle materialization rejects unsafe path: {}",
                    path.display()
                )))
            }
        }
    }
    Ok(())
}

/// Creates a VM from main.bt source and runs it once to register functions.
fn init_vm_from_main(
    source_name: &str,
    source: &str,
    base_dir: PathBuf,
    project_root: PathBuf,
) -> Result<Vm, BtError> {
    let statements = parse_app_main(source_name, source)?;
    let chunk = Compiler::with_source_file(source_name.to_string(), base_dir)
        .compile(&statements)
        .map_err(|err| BtError::Compile(err.to_string()))?;
    let mut vm = Vm::with_project_root(project_root);
    vm.load_project_extensions()
        .map_err(|err| BtError::Runtime(err.to_string()))?;
    vm.run(&chunk)
        .map_err(|err| BtError::Runtime(err.to_string()))?;
    vm.clear_output();
    Ok(vm)
}

/// Parses the regular BT script referenced by app.main.
fn parse_app_main(source_name: &str, source: &str) -> Result<Vec<Statement>, BtError> {
    let document =
        analyze_source(source_name, source).map_err(|err| BtError::Compile(err.to_string()))?;
    if document.mode != SourceMode::Script {
        return Err(BtError::Compile(format!(
            "`{}` is not a regular BT script and cannot be run as app.main",
            source_name
        )));
    }
    let tokens: Vec<Token> = tokenize(&document.body).collect();
    let mut parser = Parser::new(source_name, &document.body, tokens);
    parser
        .parse()
        .map_err(|err| BtError::Compile(err.to_string()))
}

/// Continuously processes frontend call requests and background events in the long-lived VM.
fn run_vm_loop(vm: &mut Vm, requests: Receiver<AppVmRequest>) {
    loop {
        vm.drain_timer_events();
        vm.drain_task_events();
        let request = if let Some(timeout) = vm.next_background_wait() {
            match requests.recv_timeout(timeout) {
                Ok(request) => Some(request),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match requests.recv() {
                Ok(request) => Some(request),
                Err(_) => break,
            }
        };
        if let Some(request) = request {
            request(Ok(vm));
            // The next iteration drains both inboxes before waiting again.
        }
    }
}

/// Calls the specified BT function in the long-lived VM and converts its return value to JSON.
fn call_vm(vm: &mut Vm, name: &str, args: &[JsonValue]) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("bt.call() function name cannot be empty".to_string());
    }

    vm.clear_output();
    let args = args.iter().map(json_to_bt_value).collect();
    let result = vm
        .call_global(name, args)
        .map_err(|err| err.to_string())
        .and_then(|value| serialize_result(&value));
    vm.clear_output();
    result
}

/// Borrow positional arguments without copying the original JSON tree.
///
/// The current bridge always encodes the remaining `window.bt.call(name, ...args)` arguments as a
/// JSON array. The non-array branch supports legacy callers so a direct Tauri command call does not
/// split a single object argument.
fn positional_args(args: &JsonValue) -> &[JsonValue] {
    match args {
        JsonValue::Array(values) => values,
        value => std::slice::from_ref(value),
    }
}

/// Resolves the app.main file's directory for relative includes at compile time.
fn main_base_dir(project_dir: &Path, main: &str) -> PathBuf {
    let parent = Path::new(main)
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    project_dir.join(parent)
}

/// Converts a frontend JSON value to a BT VM value.
fn json_to_bt_value(value: &JsonValue) -> Value {
    match value {
        JsonValue::Null => Value::Null,
        JsonValue::Bool(value) => Value::Bool(*value),
        JsonValue::Number(value) => json_number_to_bt_value(value),
        JsonValue::String(value) => Value::Str(value.clone()),
        JsonValue::Array(values) => {
            let mut output = Vec::with_capacity(values.len());
            // Adjacent, small records can share field names just like parse_json().
            // Each row still owns its values. A mutation promotes only its own row.
            let mut layout: Option<Rc<[String]>> = None;
            for value in values {
                match value {
                    JsonValue::Object(fields) if (1..=16).contains(&fields.len()) => {
                        let (keys, row) = match &layout {
                            Some(keys) if keys.iter().eq(fields.keys()) => {
                                let row = fields.values().map(json_to_bt_value).collect();
                                (Rc::clone(keys), row)
                            }
                            _ => {
                                let (names, row): (Vec<_>, Vec<_>) = fields
                                    .iter()
                                    .map(|(key, v)| (key.clone(), json_to_bt_value(v)))
                                    .unzip();
                                let keys: Rc<[String]> = names.into();
                                layout = Some(Rc::clone(&keys));
                                (keys, row)
                            }
                        };
                        output.push(Value::decoded_record(keys, row));
                    }
                    other => output.push(json_to_bt_value(other)),
                }
            }
            Value::Array(Rc::new(RefCell::new(output)))
        }
        JsonValue::Object(values) => {
            let mut output = IndexMap::with_capacity(values.len());
            for (key, value) in values {
                output.insert(key.clone(), json_to_bt_value(value));
            }
            Value::object(output)
        }
    }
}

/// Converts a JSON number to a BT numeric value, preferring lossless representations.
fn json_number_to_bt_value(value: &JsonNumber) -> Value {
    if let Some(value) = value.as_i64() {
        return Value::Int(value);
    }
    value.as_f64().map(Value::Float).unwrap_or(Value::Null)
}

/// Encode scalar replies directly. Structured replies retain the original JSON
/// key ordering, number normalization and nesting limit at the WebView boundary.
fn serialize_result(value: &Value) -> Result<String, String> {
    let invalid = |err| format!("BT return value cannot be converted to JSON: {err}");
    match value {
        Value::Str(text) => serde_json::to_string(text).map_err(invalid),
        Value::Int(_) | Value::Bool(_) | Value::Empty | Value::Null => Ok(value.to_json_string()),
        _ => {
            let json = value.to_json_string();
            let normalized = serde_json::from_str::<JsonValue>(&json).map_err(invalid)?;
            serde_json::to_string(&normalized).map_err(invalid)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Source includes and frontend resources stay inside the package while a VM is alive.
    #[test]
    fn encrypted_vm_reads_includes_and_resources_without_extracting_them() {
        use crate::bundle::package::{build_btr, write_portable, BtrPackage};
        let root = std::env::temp_dir().join(format!("bt-vm-btr-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let json = r#"{"app":{"name":"Protected","entry":"index.html","main":"main.bt"},"resources":["helper.bt"]}"#;
        fs::write(root.join("app.json"), json).unwrap();
        fs::write(root.join("index.html"), "in-memory").unwrap();
        fs::write(
            root.join("main.bt"),
            "include_once 'helper.bt'\nfn probe() { helper() }",
        )
        .unwrap();
        fs::write(
            root.join("helper.bt"),
            "fn helper() { fs('@/index.html').read() }",
        )
        .unwrap();
        let config = crate::app::config::load_app_json_from_str(json).unwrap();
        let mut built = build_btr(&root, &config).unwrap();
        let path = root.join("probe.btr");
        write_portable(&path, &mut built.bytes).unwrap();
        let source = ResourceSource::Btr(BtrPackage::open(&path).unwrap());
        let vm = begin_app_vm(&source, &root, Some("main.bt"))
            .unwrap()
            .unwrap()
            .wait()
            .unwrap();
        let dir = vm.temp_dir.as_ref().unwrap().path.clone();
        assert_eq!(
            vm.call("probe".into(), serde_json::json!([])).unwrap(),
            serde_json::json!("in-memory")
        );
        assert!(fs::read_dir(&dir).unwrap().next().is_none());
        drop(vm);
        assert!(!dir.exists());
        assert!(bt_path::package_entry(&dir.join("helper.bt")).is_none());
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }
    use serde_json::json;

    /// Successful and cancelled responses each complete exactly once.
    #[test]
    fn completion_is_delivered_even_when_the_worker_stops() {
        for delivered in [true, false] {
            let (send, recv) = mpsc::channel();
            let reply = VmReply {
                complete: Some(move |r| send.send(r).unwrap()),
            };
            if delivered {
                reply.send(Ok("42".into()));
            } else {
                drop(reply);
            }
            assert_eq!(recv.recv().unwrap().is_ok(), delivered);
            assert!(recv.try_recv().is_err());
        }
    }

    /// Admission failures must never run a job or strand its completion.
    #[test]
    fn saturated_and_stopped_queues_reject_without_executing_calls() {
        let (calls, inbox) = mpsc::sync_channel(1);
        let handle = AppVmHandle {
            worker: Arc::new(AppVmWorker {
                calls: Mutex::new(Some(calls)),
                thread: Mutex::new(None),
            }),
            temp_dir: None,
        };
        let (send, recv) = mpsc::channel();
        let submit = || {
            let send = send.clone();
            handle.enqueue(
                |_| panic!("no VM should run in this test"),
                move |result| {
                    send.send(result.unwrap_err()).unwrap();
                },
            );
        };
        submit();
        assert!(recv.try_recv().is_err());
        submit();
        assert!(recv.try_recv().unwrap().contains("queue is full"));
        handle.shutdown();
        submit();
        assert!(recv.try_recv().unwrap().contains("worker has exited"));
        drop(inbox);
        assert!(recv.try_recv().unwrap().contains("did not return"));
        assert!(recv.try_recv().is_err());
    }

    /// Batch admission validates the entire list before running any user code.
    #[test]
    fn batches_validate_arguments_and_bound_work() {
        for calls in [
            json!([]),
            json!([{"name":"ok"},{"name":" "}]),
            json!([{"name":"ok","args":{}}]),
            JsonValue::Array(vec![json!({"name":"ok"}); 129]),
        ] {
            assert!(batch_calls(&calls).is_err());
        }
        assert!(batch_calls(&JsonValue::Array(vec![json!({"name":"ok"}); 128])).is_ok());
    }

    /// One VM keeps its state, including earlier side effects when a later call fails.
    #[test]
    fn batches_preserve_order_and_stop_at_first_failure() {
        let mut vm = init_vm_from_main(
            "main.bt",
            "count = 0\nfn next() { count += 1\n return count }\nfn pass(x) { x }",
            PathBuf::from("."),
            PathBuf::from("."),
        )
        .unwrap();
        let calls = json!({"calls":[
            {"name":"next"}, {"name":"pass","args":[{"input":[null,42]}]},
            {"name":"pass"}, {"name":"next"}
        ]});
        let output: JsonValue =
            serde_json::from_str(&run_request(&mut vm, &calls, true).unwrap()).unwrap();
        assert_eq!(output, json!([1,{"input":[null,42]},null,2]));
        let failing = json!({"calls":[{"name":"next"},{"name":"unknown"},{"name":"next"}]});
        assert!(run_request(&mut vm, &failing, true)
            .unwrap_err()
            .contains("index 1"));
        let malformed = json!({"calls":[{"name":"next"},{"name":"next","args":false}]});
        assert!(run_request(&mut vm, &malformed, true).is_err());
        assert_eq!(call_vm(&mut vm, "next", &[]).unwrap(), "4");
    }

    /// Shared layouts must not alias row values, nested arrays or mutable properties.
    #[test]
    fn compact_bridge_records_preserve_shapes_and_independent_mutations() {
        let input = json!([{"z":0,"a":[true]}, {"z":1,"a":[false]}, {"y":2}, null, {}, 4]);
        let value = json_to_bt_value(&input);
        assert_eq!(serialize_result(&value).unwrap(), input.to_string());
        let Value::Array(rows) = &value else {
            panic!("expected rows")
        };
        let rows = rows.borrow();
        let Value::Object(first) = &rows[0] else {
            panic!("expected an object")
        };
        first.borrow_mut().insert("z".into(), Value::Int(42));
        let mut expected = input;
        expected[0]["z"] = json!(42);
        assert_eq!(serialize_result(&value).unwrap(), expected.to_string());
    }

    /// JSON sent directly to Tauri must retain string escaping and legacy object ordering.
    #[test]
    fn serialized_results_match_the_previous_json_contract() {
        for v in [
            json!("a\\b\"c\n中\u{0000}"),
            json!([1,2,null,{"z":0,"a":1}]),
            json!(-43.5),
            json!(false),
        ] {
            let result = serialize_result(&json_to_bt_value(&v)).unwrap();
            assert_eq!(serde_json::from_str::<JsonValue>(&result).unwrap(), v);
        }
        assert_eq!(serialize_result(&Value::Empty).unwrap(), "null");
        assert_eq!(serialize_result(&Value::Null).unwrap(), "null");
    }

    /// The JSON array from `window.bt.call(name, ...args)` is expanded into positional BT arguments.
    #[test]
    fn call_vm_expands_json_array_args() {
        let mut vm = init_vm_from_main(
            "main.bt",
            "fn add(a, b) { return { error:false, message:'ok', data:a + b } }",
            PathBuf::from("."),
            PathBuf::from("."),
        )
        .expect("test VM should initialize successfully");

        let value = run_request(&mut vm, &json!({"name":"add","args":[20, 22]}), false)
            .expect("multi-argument call should succeed");

        assert_eq!(
            serde_json::from_str::<JsonValue>(&value).unwrap(),
            json!({
                "error": false,
                "message": "ok",
                "data": 42
            })
        );
    }

    /// The preferred form passes a single object argument through unchanged so fields can be added easily.
    #[test]
    fn call_vm_keeps_object_arg_for_single_parameter() {
        let mut vm = init_vm_from_main(
            "main.bt",
            "fn add(args) { return { error:false, message:'ok', data:args.a + args.b } }",
            PathBuf::from("."),
            PathBuf::from("."),
        )
        .expect("test VM should initialize successfully");

        let value = run_request(
            &mut vm,
            &json!({"name":"add","args":[{ "a": 20, "b": 22 }]}),
            false,
        )
        .expect("object-argument call should succeed");

        assert_eq!(
            serde_json::from_str::<JsonValue>(&value).unwrap(),
            json!({
                "error": false,
                "message": "ok",
                "data": 42
            })
        );
    }

    /// A single JSON value passed through the legacy entry point remains one BT argument.
    #[test]
    fn legacy_args_keep_single_value() {
        let mut vm = init_vm_from_main(
            "main.bt",
            "fn pass(x) { x }",
            PathBuf::from("."),
            PathBuf::from("."),
        )
        .unwrap();
        for value in [
            json!({"name":"BT"}),
            json!(null),
            json!(false),
            json!("hello"),
        ] {
            let body = json!({"name":"pass","args":value});
            assert_eq!(
                run_request(&mut vm, &body, false).unwrap(),
                value.to_string()
            );
        }
        let body = json!({"name":"pass","args":[[{"number":u64::MAX},{"number":i64::MIN}]]});
        let output = run_request(&mut vm, &body, false).unwrap();
        let rows: JsonValue = serde_json::from_str(&output).unwrap();
        assert_eq!(rows[0]["number"].as_f64(), Some(u64::MAX as f64));
        assert_eq!(rows[1]["number"].as_i64(), Some(i64::MIN));
    }

    /// Shutting down the long-lived App VM waits for the worker and releases its FfiBuffer allocation.
    #[cfg(feature = "ffi")]
    #[test]
    fn app_vm_shutdown_releases_ffi_buffers() {
        let _resource_guard = crate::libs::ffi::lock_test_resources();
        let baseline = crate::libs::ffi::stats();
        let (calls, requests) = mpsc::sync_channel(APP_VM_QUEUE_LIMIT);
        let (ready, initialized) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("bt-app-vm-ffi-test".to_string())
            .spawn(move || {
                let mut vm = init_vm_from_main(
                    "main.bt",
                    "buffer = ffi.buffer(17)\nfn buffer_len() { buffer.len() }",
                    PathBuf::from("."),
                    PathBuf::from("."),
                )
                .expect("test App VM should initialize successfully");
                ready
                    .send(())
                    .expect("App VM initialization should be reported");
                run_vm_loop(&mut vm, requests);
            })
            .expect("App VM test thread should be created");
        initialized
            .recv()
            .expect("should wait for App VM initialization");
        let handle = AppVmHandle {
            worker: Arc::new(AppVmWorker {
                calls: Mutex::new(Some(calls)),
                thread: Mutex::new(Some(thread)),
            }),
            temp_dir: None,
        };
        assert_eq!(
            handle.call("buffer_len".to_string(), json!([])).unwrap(),
            json!(17)
        );
        assert_eq!(crate::libs::ffi::stats().buffers, baseline.buffers + 1);
        handle.shutdown();
        assert_eq!(crate::libs::ffi::stats(), baseline);
    }
}
