use flate2::read::GzDecoder;
use js_sys::SharedArrayBuffer;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::io::{Cursor, Read};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tar::Archive;
use wasm_bindgen::{JsCast, JsValue, prelude::wasm_bindgen};
use wasm_bindgen_futures::JsFuture;
use wasmer::{Extern, Function, FunctionEnv, FunctionEnvMut, Imports, Module, RuntimeError, Store, Value};
use wasmer_wasix::types::wasi::ExitCode;
use wasmer_wasix::virtual_fs::AsyncReadExt;
use wasmer_wasix::{
    WasiEnv, WasiEnvBuilder, WasiError, WasiFunctionEnv,
    virtual_fs::{AsyncWriteExt, FileSystem, create_dir_all, mem_fs},
};

use web_sys::DedicatedWorkerGlobalScope;

use super::debuggee::Debuggee;
use crate::debug::instrument::{InstrumenterResult, instrument_wasm};
use crate::types::{ProgramStart, StdoutMode, WorkerOut};

use super::io::{Stdin, Stdout};
use super::runtime::JsRuntime;
use super::cpp_stock_trace_host::{InvocationTrace, TraceImport};

use std::fmt::Debug;

thread_local! {
    // Explicitly installed by our worker entrypoint. Only immutable compiler code is retained.
    static COMPILER_MODULE_CONSTRUCTOR: RefCell<Option<js_sys::Function>> = const { RefCell::new(None) };
    static TOOLCHAIN: RefCell<Option<Rc<CompilerToolchain>>> = const { RefCell::new(None) };
    static OBJECT_BUILD_OBSERVER: RefCell<Option<js_sys::Function>> = const { RefCell::new(None) };
    static COMPILER_INSTANCE_OBSERVER: RefCell<Option<js_sys::Function>> = const { RefCell::new(None) };
    // A retained worker compiles each network binary (rustc, the linker, Python) and downloads
    // each sysroot once. Keyed by the engine's fixed URLs; every run still gets a fresh Store,
    // filesystem and Instance, so no guest state carries over.
    static NETWORK_MODULES: RefCell<HashMap<String, Module>> = RefCell::new(HashMap::new());
    // Unpacked once per worker and shared read-only: a run's writes land in private copies.
    static SYSROOTS: RefCell<HashMap<String, Arc<dyn FileSystem + Send + Sync>>> = RefCell::new(HashMap::new());
}

pub struct CompilerToolchain {
    pub compiler: Vec<u8>,
    pub sysroot: Vec<u8>,
    pub identities: (String, String, String),
    pub stock_profile: bool,
}

#[wasm_bindgen]
pub fn configure_compiler_toolchain(compiler: Vec<u8>, sysroot: Vec<u8>, compiler_hash: String, sysroot_hash: String, exceptions_hash: String, stock_profile: bool) {
    // Only the private worker entrypoint accepts this parent-owned seed. Its hashes
    // were computed from owned bytes before transport; guest filesystem bytes never enter it.
    TOOLCHAIN.with(|slot| *slot.borrow_mut() = Some(Rc::new(CompilerToolchain { compiler, sysroot, identities: (compiler_hash, sysroot_hash, exceptions_hash), stock_profile })));
}

pub fn compiler_toolchain() -> Option<Rc<CompilerToolchain>> {
    TOOLCHAIN.with(|slot| slot.borrow().clone())
}

#[wasm_bindgen]
pub fn set_object_build_observer(observer: js_sys::Function) {
    OBJECT_BUILD_OBSERVER.with(|slot| *slot.borrow_mut() = Some(observer));
}

pub async fn object_build_complete() -> Result<(), JsValue> {
    let observer = OBJECT_BUILD_OBSERVER.with(|slot| slot.borrow().clone());
    if let Some(observer) = observer {
        let promise = observer.call0(&JsValue::UNDEFINED)?;
        JsFuture::from(js_sys::Promise::resolve(&promise)).await?;
    }
    Ok(())
}

pub async fn prepare_compiler() -> Result<(), JsValue> {
    if compiler_toolchain().is_none() { return Err("Missing verified compiler toolchain".into()); }
    let constructor = COMPILER_MODULE_CONSTRUCTOR.with(|slot| slot.borrow().clone());
    if let Some(constructor) = constructor {
        let toolchain = compiler_toolchain().expect("verified toolchain");
        let bytes = unsafe { js_sys::Uint8Array::view(&toolchain.compiler) };
        JsFuture::from(js_sys::Promise::resolve(&constructor.call1(&JsValue::UNDEFINED, bytes.as_ref())?)).await?;
    }
    Ok(())
}


#[wasm_bindgen]
pub fn set_compiler_module_constructor(constructor: js_sys::Function) {
    COMPILER_MODULE_CONSTRUCTOR.with(|slot| *slot.borrow_mut() = Some(constructor));
}

#[wasm_bindgen]
pub fn set_compiler_instance_observer(observer: js_sys::Function) {
    COMPILER_INSTANCE_OBSERVER.with(|slot| *slot.borrow_mut() = Some(observer));
}

pub struct Execution {
    pub fs: mem_fs::FileSystem,
    pub stdin_buffer: js_sys::SharedArrayBuffer,
    output_bytes: Arc<AtomicU64>,
}

pub struct Step<'a> {
    // exec cannot outlive Step
    exec: &'a Execution,
    builder: WasiEnvBuilder,
    binary: Option<String>,
    sysroot: Option<String>,
    union_fs: Option<Box<dyn FileSystem>>,
    debug: bool,
    compiler: bool,
    stock_profile: bool,
    quiet: bool,
    stock_trace: Option<InvocationTrace>,
    envs: Vec<(String, String)>,
    device_files: Vec<(PathBuf, Box<dyn wasmer_wasix::virtual_fs::VirtualFile + Send + Sync>)>,
}

impl Execution {
    pub fn new(stdin_buffer: SharedArrayBuffer) -> Self {
        Self {
            fs: mem_fs::FileSystem::default(),
            stdin_buffer,
            output_bytes: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Count both streams while preserving their original delivery and contents.
    pub fn output_bytes(&self) -> u64 {
        self.output_bytes.load(Ordering::Relaxed)
    }

    pub fn step<'a>(&'a self, name: &str) -> Step<'a> {
        Step {
            exec: self,
            builder: WasiEnv::builder(name),
            binary: None,
            sysroot: None,
            union_fs: None,
            debug: false,
            compiler: false,
            stock_profile: false,
            quiet: false,
            stock_trace: None,
            envs: Vec::new(),
            device_files: Vec::new(),
        }
    }

    pub async fn read_bytes(&self, path: &str) -> Result<Vec<u8>, std::io::Error> {
        let mut file = self.fs.new_open_options().read(true).open(path)?;
        let mut wasm_bytes = Vec::new();
        file.read_to_end(&mut wasm_bytes).await?;
        Ok(wasm_bytes)
    }

    /// Optional cache reads are bounded before allocating and use fallible
    /// reservation. The owned job filesystem is immutable between tool steps.
    pub async fn read_cache_bytes(&self, path: &str, limit: usize) -> Result<Vec<u8>, std::io::Error> {
        let size = usize::try_from(self.fs.metadata(std::path::Path::new(path))?.len)
            .ok().filter(|size| *size <= limit)
            .ok_or_else(|| std::io::Error::other("cache input budget"))?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).map_err(|_| std::io::Error::other("cache input allocation"))?;
        bytes.resize(size, 0);
        let mut file = self.fs.new_open_options().read(true).open(path)?;
        file.read_exact(&mut bytes).await?;
        Ok(bytes)
    }

    #[allow(dead_code)]
    pub async fn write_bytes(&self, path: &str, bytes: &[u8]) -> Result<(), std::io::Error> {
        let mut file = self
            .fs
            .new_open_options()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        file.write_all(&bytes).await?;
        Ok(())
    }
}

impl<'a> Step<'a> {
    /// Sets the binary to be executed for this step.
    ///
    /// If it starts with a "/", it is treated as an absolute path in the current filesystem.
    pub fn binary(mut self, url_or_path: &str) -> Self {
        self.binary = Some(String::from(url_or_path));
        self
    }

    /// Only LLVM compiler/linker steps may use immutable compiler Module retention.
    pub fn compiler(mut self) -> Self {
        self.compiler = true;
        self
    }

    /// Discard this step's output: background work the student never asked to see.
    pub fn quiet(mut self) -> Self {
        self.quiet = true;
        self
    }

    /// Observe only the fixed stock compiler invocation; never a student program.
    pub fn compiler_stock(mut self, trace: Option<InvocationTrace>) -> Self {
        self.compiler = true;
        self.stock_profile = true;
        self.stock_trace = trace;
        self
    }

    /// Sets the sysroot to be used for this step.
    ///
    /// This should be a URL to a tarball which will be injected into the root of the filesystem.
    pub fn sysroot(mut self, url: &str) -> Self {
        self.sysroot = Some(String::from(url));
        self
    }

    /// Allows unioning a custom filesystem into this step's filesystem.
    ///
    /// The unioned filesystem will be layered on top of the sysroot, if any,
    /// potentially overwriting files in the sysroot if there are conflicts.
    pub fn fs(mut self, fs: Box<dyn FileSystem>) -> Self {
        self.union_fs = Some(fs);
        self
    }

    /// Adds arguments to be passed to argv.
    /// The program name is not included here.
    pub fn args<I, Arg>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = Arg>,
        Arg: AsRef<[u8]>,
    {
        self.builder.add_args(args);
        self
    }

    /// Enable/disable debug mode for this step
    pub fn debug(mut self, enable_debugging: bool) -> Self {
        self.debug = enable_debugging;
        self
    }

    pub fn envs<I, K, V>(mut self, envs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        self.envs.extend(
            envs.into_iter()
                .map(|(k, v)| (k.as_ref().to_string(), v.as_ref().to_string())),
        );
        self
    }

    /// Start the student's program the way a shell would: arguments, environment and the
    /// directory it starts in.
    pub fn program(mut self, program: &ProgramStart) -> Self {
        self.builder.add_args(&program.args);
        self.envs.extend(program.env.iter().map(|(k, v)| (k.clone(), v.clone())));
        // wasi-libc starts every program at `/`; the start-up code linked into it (or
        // Python's sitecustomize) changes to GLASSJAR_CWD before user code runs.
        if let Some(cwd) = &program.cwd {
            self.builder.set_current_dir(cwd);
            self.envs.push(("PWD".into(), cwd.clone()));
            self.envs.push(("GLASSJAR_CWD".into(), cwd.clone()));
        }
        self
    }

    pub fn device_file(mut self, path: &str, file: Box<dyn wasmer_wasix::virtual_fs::VirtualFile + Send + Sync>) -> Self {
        self.device_files
            .push((PathBuf::from(path), file));
        self
    }

    /// Runs this step to completion
    pub async fn run(mut self) -> Result<ExitCode, RuntimeError> {
        /* Download the binary from the URL / filesystem */
        let Some(binary_loc) = &self.binary else {
            return Err(RuntimeError::new("No binary specified"));
        };
        let trace = self.envs.iter().any(|(k, _)| k == "GLASSJAR_TRACE") ;
        trace_phase(trace, "begin");

        /* In debug mode, we need to instrument the binary */
        let mut debugger = None;

        let mut store = Store::default();
        let network = !self.compiler && !binary_loc.starts_with("/");
        let cached = network.then(|| NETWORK_MODULES.with(|m| m.borrow().get(binary_loc).cloned())).flatten();
        let module = if let Some(module) = cached {
            module
        } else {
            let binary_bytes = if self.compiler {
                compiler_toolchain().ok_or_else(|| RuntimeError::new("Missing verified compiler toolchain"))?.compiler.clone()
            } else if binary_loc.starts_with("/") {
                let mut wasm = self
                    .exec
                    .read_bytes(binary_loc)
                    .await
                    .ensure("Read binary from filesystem")?;

                if self.debug {
                    WorkerOut::Artifact {
                        data: &wasm,
                        name: "pre.wasm".into(),
                    }
                    .send();

                    let InstrumenterResult {
                        info,
                        wasm: instrumented_wasm,
                    } = instrument_wasm(&wasm).ensure("Instrumented WASM")?;
                    debugger = Some(Debuggee::new(info));
                    wasm = instrumented_wasm;

                    WorkerOut::Artifact {
                        data: &wasm,
                        name: "post.wasm".into(),
                    }
                    .send();
                }

                wasm
            } else {
                fetch_bytes(binary_loc)
                    .await
                    .ensure("Fetch binary from network")?
            };

            let constructor = if self.compiler {
                COMPILER_MODULE_CONSTRUCTOR.with(|slot| slot.borrow().clone())
            } else {
                None
            };
            let module = if let Some(constructor) = constructor {
                // The JS constructor synchronously takes its own snapshot before its first await.
                let bytes = unsafe { js_sys::Uint8Array::view(&binary_bytes) };
                let promise = constructor
                    .call1(&JsValue::UNDEFINED, bytes.as_ref())
                    .ensure("Constructed compiler Module")?;
                let module: js_sys::WebAssembly::Module =
                    JsFuture::from(js_sys::Promise::resolve(&promise))
                        .await
                        .ensure("Compiled compiler Module")?
                        .dyn_into()
                        .ensure("Received compiler Module")?;
                // Wasmer's supported JS conversion reparses type hints from these verified bytes.
                Module::from((module, binary_bytes))
            } else {
                Module::from_binary(&store, &binary_bytes).ensure("Created WASM module")?
            };
            if network {
                NETWORK_MODULES.with(|m| m.borrow_mut().insert(binary_loc.clone(), module.clone()));
            }
            module
        };

        trace_phase(trace, "module ready");
        /* Fetch the sysroot and union into the vfs if needed */
        if let Some(sysroot_loc) = &self.sysroot {
            let cached = SYSROOTS.with(|s| s.borrow().get(sysroot_loc).cloned());
            let sysroot_fs = match cached {
                Some(fs) => fs,
                None => {
                    let bytes = fetch_bytes(sysroot_loc).await.ensure("Fetched sysroot from network")?;
                    let unpacked = extract_tar(bytes).await.ensure("Created sysroot fs from tarball")?;
                    let fs: Arc<dyn FileSystem + Send + Sync> =
                        Arc::new(super::read_only_fs::ReadOnlyFs(Arc::new(unpacked)));
                    SYSROOTS.with(|s| s.borrow_mut().insert(sysroot_loc.clone(), fs.clone()));
                    fs
                }
            };
            self.exec.fs.union(&sysroot_fs);
        }

        /* Union user files into the vfs if needed */
        if let Some(union_fs) = self.union_fs {
            let union_fs: Arc<dyn FileSystem + Send + Sync> = Arc::new(union_fs);
            self.exec.fs.union(&union_fs);
        }

        // Programs expect /dev/null (os.devnull, logging to nowhere, shells redirecting).
        if self.exec.fs.metadata(std::path::Path::new("/dev/null")).is_err() {
            create_dir_all(&self.exec.fs, std::path::Path::new("/dev")).ensure("Created /dev")?;
            self.exec
                .fs
                .new_open_options_ext()
                .insert_device_file(PathBuf::from("/dev/null"), Box::new(wasmer_wasix::virtual_fs::NullFile::default()))
                .ensure("Registered /dev/null")?;
        }
        for (path, file) in self.device_files {
            if let Some(parent) = path.parent() {
                create_dir_all(&self.exec.fs, parent).ensure("Created device parent directory")?;
            }
            self.exec
                .fs
                .new_open_options_ext()
                .insert_device_file(path, file)
                .ensure("Registered device file")?;
        }

        trace_phase(trace, "filesystem ready");
        /* Configure a fresh Wasmer WASI environment and Instance on every invocation. */
        let instance_start = instant::Instant::now();
        for (k, v) in &self.envs {
            self.builder.add_env(k, v);
        }
        if self.stock_profile {
            // The stock environment is enforced here, never inferred from
            // WASI defaults or the student's interactive input queue.
            self.builder.get_env_mut().clear();
            self.builder.set_current_dir("/");
        }
        let mut builder = self
            .builder
            .runtime(JsRuntime::instance())
            .fs(Arc::new(self.exec.fs.clone()) as Arc<dyn FileSystem + Send + Sync>)
            .stdout(Box::new(Stdout::new_counted(StdoutMode::Out, self.exec.output_bytes.clone())))
            .stderr(Box::new(Stdout::new_counted(StdoutMode::Err, self.exec.output_bytes.clone())))
            .stdin(Box::new(Stdin::new(&self.exec.stdin_buffer)));
        if self.stock_profile {
            builder = builder.stdin(Box::new(wasmer_wasix::virtual_fs::NullFile::default()));
        }
        if self.quiet {
            builder = builder
                .stdout(Box::new(wasmer_wasix::virtual_fs::NullFile::default()))
                .stderr(Box::new(wasmer_wasix::virtual_fs::NullFile::default()));
        }

        builder
            .add_preopen_dir("/")
            .ensure("Preopened root directory")?;

        trace_phase(trace, "environment built");
        let mut dynamic = false;
        /* Instantiate and run the binary */
        let instance = if let Some(debugger) = debugger {
            let wasi_env = builder.build().ensure("Built WASI environment")?;
            let mut wasi_func_env = WasiFunctionEnv::new(&mut store, wasi_env);

            let mut imports = wasi_func_env
                .import_object(&mut store, &module)
                .ensure("Created WASI import object")?;

            debugger.attach(&mut store, &mut imports);
            immediate_zero_timeout_polls(&mut store, &wasi_func_env.env, &mut imports);

            let instance = wasmer::Instance::new(&mut store, &module, &imports)
                .ensure("Created instance with debug imports")?;

            wasi_func_env
                .initialize(&mut store, instance.clone())
                .ensure("Initialized WASI")?;

            instance
        } else if self.stock_profile && self.stock_trace.is_some() {
            let wasi_env = builder.build().ensure("Built stock compiler WASI environment")?;
            let mut wasi_func_env = WasiFunctionEnv::new(&mut store, wasi_env);
            let mut imports = wasi_func_env.import_object(&mut store, &module).ensure("Created stock compiler WASI imports")?;
            let trace = TraceImport::attach(&mut store, &mut imports, &module, self.stock_trace.take().expect("stock trace"));
            immediate_zero_timeout_polls(&mut store, &wasi_func_env.env, &mut imports);
            let instance = wasmer::Instance::new(&mut store, &module, &imports).ensure("Created stock compiler instance with observation")?;
            TraceImport::bind(&trace, &mut store, &instance);
            wasi_func_env.initialize(&mut store, instance.clone()).ensure("Initialized stock compiler WASI")?;
            instance
        } else if super::dynlink::loads(&module) {
            // A dynamically linked WASI program: our loader puts it and its libraries in
            // one memory and serves dlopen. WASI is built by hand so poll_oneoff is wrapped.
            let wasi_env = builder.build().ensure("Built WASI environment")?;
            let mut wasi_func_env = WasiFunctionEnv::new(&mut store, wasi_env);
            let mut imports = wasmer_wasix::generate_import_object_from_env(&mut store, &wasi_func_env.env, wasmer_wasix::WasiVersion::Snapshot1);
            immediate_zero_timeout_polls(&mut store, &wasi_func_env.env, &mut imports);
            let fs: Arc<dyn FileSystem + Send + Sync> = Arc::new(self.exec.fs.clone());
            dynamic = true;
            super::dynlink::instantiate(&mut store, module.clone(), &mut wasi_func_env, imports, fs)?
        } else if module.custom_sections("dylink.0").next().is_some() {
            // A dynamically linked main module (WASIX): Wasmer's linker lays out memory,
            // loads the libraries it needs and serves dlopen. It builds the imports itself,
            // so poll_oneoff is not wrapped on this path.
            let (instance, _env) = builder
                .instantiate(module.clone(), &mut store)
                .map_err(|e| RuntimeError::new(format!("Linked dynamic module: {e:?}")))?;
            instance
        } else {
            // Built by hand, like the debug path, so poll_oneoff can be wrapped.
            let wasi_env = builder.build().ensure("Built WASI environment")?;
            let mut wasi_func_env = WasiFunctionEnv::new(&mut store, wasi_env);
            let mut imports = wasi_func_env.import_object(&mut store, &module).ensure("Created WASI import object")?;
            immediate_zero_timeout_polls(&mut store, &wasi_func_env.env, &mut imports);
            let instance = wasmer::Instance::new(&mut store, &module, &imports).ensure("Created Wasmer instance")?;
            wasi_func_env.initialize(&mut store, instance.clone()).ensure("Initialized WASI")?;
            instance
        };

        if self.compiler {
            COMPILER_INSTANCE_OBSERVER.with(|slot| {
                if let Some(observer) = slot.borrow().as_ref() {
                    let milliseconds = instance_start.elapsed().as_secs_f64() * 1000.0;
                    let _ = observer.call1(&JsValue::UNDEFINED, &milliseconds.into());
                }
            });
        }

        trace_phase(trace, "instantiated");
        let start = instance
            .exports
            .get_function("_start")
            .ensure("Found _start export")?;

        /* Prevent `exit(0)` from being treated as an error */
        let outcome = start.call(&mut store, &[]);
        trace_phase(trace, "program finished");
        if dynamic {
            super::dynlink::finish();
        }
        if let Err(err) = outcome {
            let wasi_err = err.downcast_ref::<WasiError>();
            let Some(wasi_err) = wasi_err else {
                return Err(err);
            };

            let WasiError::Exit(code) = wasi_err else {
                return Err(err);
            };

            return Ok(*code);
        }

        Ok(0.into())
    }
}

/// Waits before each retry of a failed download.
const FETCH_RETRY_DELAYS_MS: [i32; 2] = [250, 1000];

/// Download `url`, retrying network failures. Chrome can fail a worker's fetch outright
/// when the page is prefetching the same large file at the same moment.
pub async fn fetch_bytes(url: &str) -> Result<Vec<u8>, JsValue> {
    let mut delays = FETCH_RETRY_DELAYS_MS.iter();
    loop {
        match fetch_bytes_once(url).await {
            Ok(Some(bytes)) => return Ok(bytes),
            // An HTTP error status is an answer, not a network failure: don't retry it.
            Ok(None) => return Err(JsValue::from_str(&format!("{url} returned an HTTP error"))),
            Err(err) => match delays.next() {
                Some(&ms) => sleep_ms(ms).await,
                None => return Err(err),
            },
        }
    }
}

async fn fetch_bytes_once(url: &str) -> Result<Option<Vec<u8>>, JsValue> {
    let scope = DedicatedWorkerGlobalScope::from(JsValue::from(js_sys::global()));
    let response: web_sys::Response = JsFuture::from(scope.fetch_with_str(url))
        .await?
        .dyn_into()?;
    if !response.ok() {
        return Ok(None);
    }
    let buffer = JsFuture::from(response.array_buffer()?).await?;
    Ok(Some(js_sys::Uint8Array::new(&buffer).to_vec()))
}

async fn sleep_ms(ms: i32) {
    let promise = js_sys::Promise::new(&mut |resolve, _reject| {
        let scope = DedicatedWorkerGlobalScope::from(JsValue::from(js_sys::global()));
        let _ = scope.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
    });
    let _ = JsFuture::from(promise).await;
}

/// Unpacks a tar archive compressed with zstd or gzip, told apart by zstd's magic number.
pub async fn extract_tar(data: Vec<u8>) -> Result<mem_fs::FileSystem, std::io::Error> {
    let zstd = data.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]);
    let data = Cursor::new(data);
    let decoder: Box<dyn Read> = if zstd {
        Box::new(ruzstd::decoding::StreamingDecoder::new(data).map_err(std::io::Error::other)?)
    } else {
        Box::new(GzDecoder::new(data))
    };
    let mut archive = Archive::new(decoder);

    let fs = mem_fs::FileSystem::default();

    for entry in archive.entries()? {
        let mut entry = entry?;
        let is_dir = entry.header().entry_type().is_dir();
        let abs_path = PathBuf::from(format!("/{}", entry.path()?.to_string_lossy()));

        if is_dir {
            // in the case that a file is listed before the parent directory
            create_dir_all(&fs, &abs_path).expect("Created directory");
        } else {
            if let Some(parent) = abs_path.parent() {
                create_dir_all(&fs, &parent).expect("Created parent directories");
            }
            let mut file = fs
                .new_open_options()
                .create(true)
                .write(true)
                .open(&abs_path)
                .expect("Created file");

            let mut contents = Vec::new();
            entry.read_to_end(&mut contents)?;
            file.write(&contents).await.expect("Wrote file");
        }
    }
    Ok(fs)
}

trait Ensure<T> {
    fn ensure(self, message: &str) -> Result<T, RuntimeError>;
}

impl<T, E: Debug> Ensure<T> for Result<T, E> {
    fn ensure(self, message: &str) -> Result<T, RuntimeError> {
        self.map_err(|e| RuntimeError::new(format!("{message}: {:?}", e)))
    }
}

/// Fixes two ways Wasmer's poll_oneoff panics a worker. It reads a relative clock subscription
/// with a zero timeout, which is how C libraries ask "is anything ready right now?"
/// (poll(fds, n, 0), select(..., 0)), as a wait with no deadline, which blocks the worker's
/// only thread; and it underflows on an absolute deadline that has already passed (sleep(0)).
/// Zero becomes 1ns, Wasmer's own "check now", and absolute deadlines become relative.
/// Python's selectors, asyncio, subprocess and time.sleep(0) need this.
fn immediate_zero_timeout_polls(store: &mut Store, env: &FunctionEnv<WasiEnv>, imports: &mut Imports) {
    let Some(Extern::Function(wasi_poll)) = imports.get_export("wasi_snapshot_preview1", "poll_oneoff") else {
        return;
    };
    // The JS backend only takes plain functions, so the wrapped import travels in the env.
    let poll_env = FunctionEnv::new(store, PollEnv { wasi: env.clone(), wasi_poll });
    let wrapped = Function::new_typed_with_env(store, &poll_env, poll_oneoff_immediate_zero);
    imports.define("wasi_snapshot_preview1", "poll_oneoff", wrapped);
}

struct PollEnv {
    wasi: FunctionEnv<WasiEnv>,
    wasi_poll: Function,
}

fn poll_oneoff_immediate_zero(
    mut ctx: FunctionEnvMut<PollEnv>,
    subscriptions: i32,
    events: i32,
    count: i32,
    written: i32,
) -> Result<i32, RuntimeError> {
    const SUBSCRIPTION_SIZE: u64 = 48; // wasi_snapshot_preview1 `subscription`
    const CLOCK_TAG: u8 = 0;
    const ABSTIME: u16 = 1;
    let (data, mut store) = ctx.data_and_store_mut();
    let wasi_poll = data.wasi_poll.clone();
    if let Some(view) = data.wasi.as_ref(&store).try_memory_view(&store) {
        for i in 0..(count.max(0) as u64) {
            let base = subscriptions as u32 as u64 + i * SUBSCRIPTION_SIZE;
            let (mut tag, mut timeout, mut flags) = ([0u8; 1], [0u8; 8], [0u8; 2]);
            if view.read(base + 8, &mut tag).is_err() || tag[0] != CLOCK_TAG { continue; }
            if view.read(base + 24, &mut timeout).is_err() || view.read(base + 40, &mut flags).is_err() { continue; }
            let (deadline, flags) = (u64::from_le_bytes(timeout), u16::from_le_bytes(flags));
            if flags & ABSTIME != 0 {
                // Wasmer subtracts "now" from an absolute deadline and panics once it has
                // passed (sleep(0) asks for exactly that). Its clock on the web is the wall
                // clock (Date), the same one the guest read, so make the wait relative here.
                let now = (js_sys::Date::now() * 1_000_000.0) as u64;
                let _ = view.write(base + 24, &deadline.saturating_sub(now).max(1).to_le_bytes());
                let _ = view.write(base + 40, &(flags & !ABSTIME).to_le_bytes());
            } else if deadline == 0 {
                let _ = view.write(base + 24, &1u64.to_le_bytes());
            }
        }
    }
    let result = wasi_poll.call(&mut store, &[Value::I32(subscriptions), Value::I32(events), Value::I32(count), Value::I32(written)])?;
    Ok(result.first().and_then(Value::i32).unwrap_or(0))
}

thread_local! { static TRACE_START: std::cell::Cell<f64> = const { std::cell::Cell::new(0.0) }; }

/// Experiment: logs the time since the step started, when GLASSJAR_TRACE is in its environment.
fn trace_phase(on: bool, name: &str) {
    if !on { return; }
    let now = js_sys::Date::now();
    let performance = js_sys::Reflect::get(&js_sys::global(), &"performance".into()).ok();
    let now = performance
        .and_then(|p| js_sys::Reflect::get(&p, &"now".into()).ok().and_then(|f| f.dyn_into::<js_sys::Function>().ok()).and_then(|f| f.call0(&p).ok()))
        .and_then(|v| v.as_f64())
        .unwrap_or(now);
    if name == "begin" { TRACE_START.with(|t| t.set(now)); }
    let elapsed = now - TRACE_START.with(|t| t.get());
    let log = js_sys::Function::new_with_args("m", "console.log(m)");
    let _ = log.call1(&JsValue::UNDEFINED, &format!("[trace] {elapsed:8.2} ms  {name}").into());
}
