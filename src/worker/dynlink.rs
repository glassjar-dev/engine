//! A dynamic loader for WASI programs, in the role ld.so plays on Linux.
//!
//! It runs a position-independent main module (`wasm-ld -pie`) together with the shared
//! libraries it names, in one memory and one function table, and serves `dlopen`/`dlsym`
//! so the program can load more while it runs: this is how CPython imports compiled
//! extension modules. The format is the WebAssembly tool-conventions "dylink.0" one that
//! the stock WASI SDK emits.
//!
//! The program may instead be an ordinary fixed-address one that hosts shared libraries:
//! it exports its symbols, memory, table and stack pointer, imports `dlopen` from here,
//! and names the libraries linked into it in a "provides" section. Only what it loads is
//! position-independent, so the program itself runs at full speed.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;

use futures::FutureExt;
use wasmer::js::AsJs;
use wasmer::{
    AsEngineRef, AsStoreMut, AsStoreRef, Extern, ExternType, Function, FunctionEnv, FunctionEnvMut,
    FunctionType, Global, Imports, Instance, Memory, MemoryType, Module, RuntimeError, Store,
    Table, TableType, Tag, TagType, Type, Value,
};
use wasmer_wasix::virtual_fs::{AsyncReadExt, FileSystem};
use wasmer_wasix::{WasiFunctionEnv, WasiModuleInstanceHandles, WasiModuleTreeHandles};

const PAGE: u32 = 65536;
/// CPython's own WASI build asks the linker for a 16 MiB stack; a loaded program gets the same.
const STACK_SIZE: u32 = 16 << 20;
const BINDING_WEAK: u32 = 1;
const HOST_LIBRARY: &str = "libdl.so";
const PROGRAM: &str = "<program>";
/// The handle `dlopen(NULL)` returns: `dlsym` on it searches every loaded library.
const WHOLE_PROGRAM: i32 = -1;
/// Where a library named without a directory (a module's "needed" list) is looked up.
const LIBRARY_PATH: [&str; 3] = ["/usr/local/lib", "/usr/lib", "/lib"];

/// Entry points of a single module, not symbols other modules may bind to.
const PRIVATE_EXPORTS: [&str; 4] =
    ["_start", "_initialize", "__wasm_call_ctors", "__wasm_apply_data_relocs"];

thread_local! {
    static LOADER: RefCell<Option<Loader>> = const { RefCell::new(None) };
    /// Compiled libraries, kept for the life of the worker: path and size -> module.
    static COMPILED: RefCell<HashMap<(String, usize), Module>> = RefCell::new(HashMap::new());
}

/// Wasmer's JS handles are not `Send`, but a function environment must be.
/// A worker runs on one thread.
struct Local<T>(T);
unsafe impl<T> Send for Local<T> {}
unsafe impl<T> Sync for Local<T> {}

type Fallible<T> = Result<T, String>;

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// True for a program this loader runs: one that hosts shared libraries, or a dynamically
/// linked one (a "dylink.0" section).
pub fn loads(module: &Module) -> bool {
    provides(module).is_some() || module.custom_sections("dylink.0").next().is_some()
}

/// The libraries linked into a hosting program: the names in its "provides" section.
fn provides(module: &Module) -> Option<HashSet<String>> {
    let section = module.custom_sections("provides").next()?;
    Some(String::from_utf8_lossy(&section).split(' ').map(str::to_string).collect())
}

// ── dylink.0 ────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Dylink {
    memory_size: u32,
    memory_align: u32,
    table_size: u32,
    /// The smallest memory, in pages, the module's memory import accepts.
    memory_pages: u32,
    needed: Vec<String>,
    weak_imports: HashSet<String>,
}

/// Reads the "dylink.0" section: what the module needs from its loader.
fn parse_dylink(module: &Module, name: &str) -> Fallible<Dylink> {
    let section = module
        .custom_sections("dylink.0")
        .next()
        .ok_or_else(|| format!("{name} has no dylink.0 section"))?;
    let mut at = 0;
    fn leb(bytes: &[u8], at: &mut usize) -> u32 {
        let (mut result, mut shift) = (0u32, 0);
        loop {
            let byte = bytes[*at];
            *at += 1;
            result |= u32::from(byte & 0x7f) << shift;
            shift += 7;
            if byte & 0x80 == 0 {
                return result;
            }
        }
    }
    fn string(bytes: &[u8], at: &mut usize) -> String {
        let length = leb(bytes, at) as usize;
        *at += length;
        String::from_utf8_lossy(&bytes[*at - length..*at]).into_owned()
    }

    let mut info = Dylink { memory_align: 1, ..Dylink::default() };
    while at < section.len() {
        let kind = section[at];
        at += 1;
        let end = leb(&section, &mut at) as usize + at;
        match kind {
            1 => {
                info.memory_size = leb(&section, &mut at);
                info.memory_align = 1 << leb(&section, &mut at);
                info.table_size = leb(&section, &mut at);
            }
            2 => {
                for _ in 0..leb(&section, &mut at) {
                    info.needed.push(string(&section, &mut at));
                }
            }
            4 => {
                for _ in 0..leb(&section, &mut at) {
                    string(&section, &mut at);
                    let field = string(&section, &mut at);
                    if leb(&section, &mut at) & BINDING_WEAK != 0 {
                        info.weak_imports.insert(field);
                    }
                }
            }
            _ => {}
        }
        at = end;
    }
    info.memory_pages = module
        .imports()
        .find_map(|import| match import.ty() {
            ExternType::Memory(memory) => Some(memory.minimum.0),
            _ => None,
        })
        .unwrap_or(0);
    Ok(info)
}

// ── The loader ──────────────────────────────────────────────────────────────

struct Library {
    name: String,
    module: Module,
    info: Dylink,
    memory_base: u32,
    table_base: u32,
    instance: Option<Instance>,
}

struct GotEntry {
    global: Global,
    function: bool,
    name: String,
    weak: bool,
}

struct Loader {
    fs: Arc<dyn FileSystem + Send + Sync>,
    /// A library's handle is its index + 1.
    libraries: Vec<Library>,
    /// Symbol name -> index of the library that defines it. First definition wins.
    definers: HashMap<String, usize>,
    /// dlopen and friends: the loader stands in for libdl.so.
    host_functions: HashMap<String, Function>,
    /// Addresses the loader itself defines, such as the heap bounds.
    loader_symbols: HashMap<String, u32>,
    got: HashMap<String, Global>,
    unresolved_got: Vec<GotEntry>,
    table_slots: HashMap<(usize, String), u32>,
    /// Libraries that are part of a hosting program, and so never loaded.
    provided: HashSet<String>,
    /// A hosting program's functions already have table slots: function -> slot,
    /// read from its table when the first address is asked for.
    program_slots: Option<js_sys::Map>,
    memory: Memory,
    table: Table,
    stack_pointer: Global,
    /// Exception tags no library defines, such as the one C++ throws with.
    tags: HashMap<String, Tag>,
    wasi: Imports,
    /// libffi's callers, by signature: each is a slot in the table.
    ffi_callers: HashMap<String, u32>,
    ffi_closures: HashMap<String, Module>,
    /// Table slots of freed closures, to hand out again.
    ffi_free_slots: Vec<u32>,
    dl_error: Option<String>,
    dl_error_buffer: i32,
}

/// A function import whose definer was not instantiated yet: resolved on
/// first call.
struct Stub {
    name: String,
    target: Option<Local<Function>>,
}

fn call_stub(mut env: FunctionEnvMut<Stub>, args: &[Value]) -> Result<Vec<Value>, RuntimeError> {
    let (stub, mut store) = env.data_and_store_mut();
    if stub.target.is_none() {
        stub.target = lookup_function(&stub.name).map(Local);
    }
    let Some(target) = &stub.target else {
        return Err(RuntimeError::new(format!("undefined symbol: {}", stub.name)));
    };
    let target = target.0.clone();
    target.call(&mut store, args).map(Vec::from)
}

fn with_loader<T>(run: impl FnOnce(&mut Loader) -> T) -> T {
    LOADER.with(|loader| run(loader.borrow_mut().as_mut().expect("loader is running")))
}

fn lookup_function(name: &str) -> Option<Function> {
    with_loader(|loader| loader.function(name))
}

impl Loader {
    /// Every module has to share a tag for a throw in one to be caught in another. A
    /// library may define it, as libsetjmp does the one longjmp throws; the C++ one no
    /// library defines, so the first to ask for it makes it.
    fn tag(&mut self, store: &mut impl AsStoreMut, name: &str, ty: &TagType) -> Tag {
        let defined = self.definers.get(name).and_then(|&index| {
            let instance = self.libraries[index].instance.as_ref()?;
            instance.exports.get::<Tag>(name).ok().cloned()
        });
        defined.unwrap_or_else(|| {
            self.tags.entry(name.to_string()).or_insert_with(|| Tag::new(store, ty.params.clone())).clone()
        })
    }

    fn function(&self, name: &str) -> Option<Function> {
        if let Some(&index) = self.definers.get(name) {
            let instance = self.libraries[index].instance.as_ref()?;
            return instance.exports.get_function(name).ok().cloned();
        }
        self.host_functions.get(name).cloned()
    }

    /// Compiles `name` and everything it needs that is not loaded yet,
    /// breadth-first: also the order symbols are looked up in.
    fn discover(&mut self, store: &impl AsEngineRef, name: &str) -> Fallible<Vec<usize>> {
        let mut added = Vec::new();
        let mut queue = VecDeque::from([name.to_string()]);
        while let Some(next) = queue.pop_front() {
            if next == HOST_LIBRARY
                || self.provided.contains(&next)
                || self.libraries.iter().any(|library| library.name == next)
            {
                continue;
            }
            let module = self.compile(store, &next)?;
            let index = self.add(&next, module)?;
            queue.extend(self.libraries[index].info.needed.iter().cloned());
            added.push(index);
        }
        Ok(added)
    }

    /// Registers a compiled module and the symbols it defines.
    fn add(&mut self, name: &str, module: Module) -> Fallible<usize> {
        // A hosting program is not relocated: it has nothing to ask of its loader.
        let info = if name == PROGRAM && !self.provided.is_empty() { Dylink::default() } else { parse_dylink(&module, name)? };
        let index = self.libraries.len();
        for export in module.exports() {
            if !PRIVATE_EXPORTS.contains(&export.name()) {
                self.definers.entry(export.name().to_string()).or_insert(index);
            }
        }
        self.libraries.push(Library { name: name.to_string(), module, info, memory_base: 0, table_base: 0, instance: None });
        Ok(index)
    }

    /// A name with a directory is that file; a bare name is searched for in `LIBRARY_PATH`.
    fn compile(&self, store: &impl AsEngineRef, name: &str) -> Fallible<Module> {
        let candidates: Vec<String> = if name.contains('/') {
            vec![name.to_string()]
        } else {
            LIBRARY_PATH.iter().map(|directory| format!("{directory}/{name}")).collect()
        };
        for path in candidates {
            let Ok(metadata) = self.fs.metadata(Path::new(&path)) else {
                continue;
            };
            let key = (path, metadata.len as usize);
            if let Some(module) = COMPILED.with(|cache| cache.borrow().get(&key).cloned()) {
                return Ok(module);
            }
            let mut bytes = Vec::new();
            let mut file = self.fs.new_open_options().read(true).open(&key.0).map_err(text)?;
            // The engine's filesystems are in memory: a read completes at once.
            match file.read_to_end(&mut bytes).now_or_never() {
                Some(Ok(_)) => {}
                _ => return Err(format!("{name}: cannot read {}", key.0)),
            }
            let module = Module::new(store, &bytes).map_err(|error| format!("{name}: {error}"))?;
            COMPILED.with(|cache| cache.borrow_mut().insert(key, module.clone()));
            return Ok(module);
        }
        Err(format!("{name}: library not found"))
    }

    /// Instantiates libraries that have a memory base and fills in the GOT.
    /// Returns the functions still to call, in order: every module's data
    /// relocations, then every library's constructors.
    fn link(&mut self, store: &mut impl AsStoreMut, added: &[usize]) -> Fallible<Vec<Function>> {
        // Dependencies first, so that most imports bind straight to an export.
        fn visit(loader: &Loader, index: usize, added: &[usize], ordered: &mut Vec<usize>) {
            if ordered.contains(&index) || !added.contains(&index) {
                return;
            }
            // Mark before descending, so a dependency cycle ends.
            ordered.push(index);
            let at = ordered.len() - 1;
            for needed in &loader.libraries[index].info.needed {
                if let Some(dependency) = loader.libraries.iter().position(|l| &l.name == needed) {
                    visit(loader, dependency, added, ordered);
                }
            }
            let moved = ordered.remove(at);
            ordered.push(moved);
        }
        let mut ordered = Vec::new();
        for &index in added {
            visit(self, index, added, &mut ordered);
        }

        for &index in &ordered {
            self.libraries[index].table_base = self.table.size(store);
            let table_size = self.libraries[index].info.table_size;
            self.table.grow(store, table_size, Value::FuncRef(None)).map_err(text)?;
            let imports = self.imports(store, index)?;
            let library = &mut self.libraries[index];
            let instance = Instance::new(store, &library.module, &imports)
                .map_err(|error| format!("{}: {error}", library.name))?;
            library.instance = Some(instance);
        }

        for entry in std::mem::take(&mut self.unresolved_got) {
            let address = self.address(store, &entry.name, Some(entry.function), None)?;
            if address.is_none() && !entry.weak {
                return Err(format!("undefined symbol: {}", entry.name));
            }
            entry.global.set(store, Value::I32(address.unwrap_or(0) as i32)).map_err(text)?;
        }

        let mut pending = Vec::new();
        for name in ["__wasm_apply_data_relocs", "_initialize"] {
            for &index in &ordered {
                let instance = self.libraries[index].instance.as_ref().expect("just instantiated");
                pending.extend(instance.exports.get_function(name).ok().cloned());
            }
        }
        Ok(pending)
    }

    fn imports(&mut self, store: &mut impl AsStoreMut, index: usize) -> Fallible<Imports> {
        let library = &self.libraries[index];
        let (memory_base, table_base) = (library.memory_base as i32, library.table_base as i32);
        let wanted: Vec<_> = library
            .module
            .imports()
            .map(|import| (import.module().to_string(), import.name().to_string(), import.ty().clone()))
            .collect();
        let weak = library.info.weak_imports.clone();
        let library_name = library.name.clone();

        let mut imports = Imports::new();
        for (module, name, ty) in wanted {
            let value: Extern = match (module.as_str(), name.as_str(), ty) {
                ("wasi_snapshot_preview1", _, _) => self
                    .wasi
                    .get_export(&module, &name)
                    .ok_or_else(|| format!("{library_name}: no WASI function {name}"))?,
                ("env", "memory", _) => self.memory.clone().into(),
                ("env", "__indirect_function_table", _) => self.table.clone().into(),
                ("env", "__stack_pointer", _) => self.stack_pointer.clone().into(),
                ("env", "__memory_base", _) => Global::new(store, Value::I32(memory_base)).into(),
                ("env", "__table_base", _) => Global::new(store, Value::I32(table_base)).into(),
                ("env", _, ExternType::Function(ty)) => self.bind_function(store, &name, ty).into(),
                ("env", _, ExternType::Tag(ty)) => self.tag(store, &name, &ty).into(),
                ("GOT.mem" | "GOT.func", _, _) => {
                    let function = module == "GOT.func";
                    self.got_entry(store, function, &name, weak.contains(&name)).into()
                }
                (_, _, ty) => {
                    return Err(format!("{library_name}: unsupported import {module}.{name} ({ty:?})"));
                }
            };
            imports.define(&module, &name, value);
        }
        Ok(imports)
    }

    /// Binds directly to the export when its definer is already running,
    /// otherwise through a stub that looks the function up on first call.
    fn bind_function(&mut self, store: &mut impl AsStoreMut, name: &str, ty: FunctionType) -> Function {
        if let Some(function) = self.function(name) {
            return function;
        }
        let env = FunctionEnv::new(store, Stub { name: name.to_string(), target: None });
        Function::new_with_env(store, &env, ty, call_stub)
    }

    /// A GOT entry is a global holding a symbol's address, shared by every
    /// module that imports it and filled in once the definer is instantiated.
    fn got_entry(&mut self, store: &mut impl AsStoreMut, function: bool, name: &str, weak: bool) -> Global {
        let key = format!("{}.{name}", if function { "GOT.func" } else { "GOT.mem" });
        if let Some(global) = self.got.get(&key) {
            return global.clone();
        }
        let global = Global::new_mut(store, Value::I32(0));
        self.got.insert(key, global.clone());
        self.unresolved_got.push(GotEntry { global: global.clone(), function, name: name.to_string(), weak });
        global
    }

    /// The address of a symbol as C code sees it: a table slot for a
    /// function, a memory address for data. `function` restricts the kind;
    /// `library` restricts the search to one library, as dlsym does.
    fn address(
        &mut self,
        store: &mut impl AsStoreMut,
        name: &str,
        function: Option<bool>,
        library: Option<usize>,
    ) -> Fallible<Option<u32>> {
        if function != Some(true) {
            if let Some(&address) = self.loader_symbols.get(name) {
                return Ok(Some(address));
            }
        }
        let Some(index) = library.or_else(|| self.definers.get(name).copied()) else {
            return Ok(None);
        };
        let Some(instance) = self.libraries[index].instance.as_ref() else {
            return Ok(None);
        };
        if function != Some(false) {
            if let Ok(target) = instance.exports.get_function(name) {
                let key = (index, name.to_string());
                if let Some(&slot) = self.table_slots.get(&key) {
                    return Ok(Some(slot));
                }
                let target = target.clone();
                let slot = match self.program_slot(store, index, &target) {
                    Some(slot) => slot,
                    None => self.table.grow(store, 1, Value::FuncRef(Some(target))).map_err(text)?,
                };
                self.table_slots.insert(key, slot);
                return Ok(Some(slot));
            }
        }
        if function != Some(true) {
            // A data export is an offset from the start of its module's data.
            if let Ok(global) = instance.exports.get_global(name) {
                if let Value::I32(offset) = global.get(store) {
                    return Ok(Some(self.libraries[index].memory_base + offset as u32));
                }
            }
        }
        Ok(None)
    }

    /// The slot a hosting program's own table holds `function` in, if it does: the
    /// address the program itself uses for it.
    fn program_slot(&mut self, store: &impl AsStoreRef, index: usize, function: &Function) -> Option<u32> {
        if index != 0 || self.provided.is_empty() {
            return None;
        }
        let slots = self.program_slots.get_or_insert_with(|| {
            let slots = js_sys::Map::new();
            let table: js_sys::WebAssembly::Table = Extern::Table(self.table.clone()).as_jsvalue(store).into();
            for slot in 0..table.length() {
                if let Ok(value) = table.get(slot) {
                    if !value.is_null() && !slots.has(&value) {
                        slots.set(&value, &slot.into());
                    }
                }
            }
            slots
        });
        slots.get(&Extern::Function(function.clone()).as_jsvalue(store)).as_f64().map(|slot| slot as u32)
    }

    fn read_string(&self, store: &impl AsStoreRef, pointer: i32) -> Fallible<String> {
        let view = self.memory.view(store);
        let mut bytes = Vec::new();
        let mut at = pointer as u32 as u64;
        loop {
            let mut byte = [0u8];
            view.read(at, &mut byte).map_err(text)?;
            if byte[0] == 0 {
                return Ok(String::from_utf8_lossy(&bytes).into_owned());
            }
            bytes.push(byte[0]);
            at += 1;
        }
    }
}

fn align_up(value: u32, alignment: u32) -> u32 {
    value.div_ceil(alignment) * alignment
}

// ── dlopen, dlsym, dlerror: called by the program through libc's names ──────

fn call_i32(store: &mut impl AsStoreMut, name: &str, args: &[Value]) -> Fallible<i32> {
    let function = lookup_function(name).ok_or_else(|| format!("undefined symbol: {name}"))?;
    match function.call(store, args).map_err(text)?.first() {
        Some(Value::I32(value)) => Ok(*value),
        _ => Ok(0),
    }
}

fn dlopen(mut env: FunctionEnvMut<()>, name: i32, _flags: i32) -> i32 {
    let mut store = env.as_store_mut();
    if name == 0 {
        return WHOLE_PROGRAM;
    }
    let result = (|| -> Fallible<i32> {
        let name = with_loader(|loader| loader.read_string(&store, name))?;
        if let Some(handle) = with_loader(|loader| loader.libraries.iter().position(|l| l.name == name)) {
            return Ok(handle as i32 + 1);
        }
        let added = with_loader(|loader| loader.discover(&store, &name))?;
        // The program is running, so the heap owns all free memory: take the
        // new modules' data from malloc, and zero it as a fresh page would be.
        for &index in &added {
            let (size, align) = with_loader(|loader| {
                let info = &loader.libraries[index].info;
                (info.memory_size, info.memory_align.max(16))
            });
            if size == 0 {
                continue;
            }
            let args = [Value::I32(align as i32), Value::I32(align_up(size, align) as i32)];
            let base = call_i32(&mut store, "aligned_alloc", &args)?;
            if base == 0 {
                return Err(format!("{name}: out of memory"));
            }
            with_loader(|loader| {
                loader.libraries[index].memory_base = base as u32;
                let zeros = vec![0u8; size as usize];
                loader.memory.view(&store).write(base as u32 as u64, &zeros).map_err(text)
            })?;
        }
        let pending = with_loader(|loader| loader.link(&mut store, &added))?;
        for function in pending {
            function.call(&mut store, &[]).map_err(text)?;
        }
        Ok(added[0] as i32 + 1)
    })();
    result.unwrap_or_else(|error| {
        with_loader(|loader| loader.dl_error = Some(error));
        0
    })
}

fn dlsym(mut env: FunctionEnvMut<()>, handle: i32, name: i32) -> i32 {
    let mut store = env.as_store_mut();
    with_loader(|loader| {
        let result = (|| -> Fallible<i32> {
            let name = loader.read_string(&store, name)?;
            let index = (handle != WHOLE_PROGRAM).then(|| (handle as usize).wrapping_sub(1));
            if index.is_some_and(|index| index >= loader.libraries.len()) {
                return Err("invalid handle".to_string());
            }
            let address = loader.address(&mut store, &name, None, index)?;
            address.map(|address| address as i32).ok_or_else(|| format!("undefined symbol: {name}"))
        })();
        result.unwrap_or_else(|error| {
            loader.dl_error = Some(error);
            0
        })
    })
}

fn dlerror(mut env: FunctionEnvMut<()>) -> i32 {
    let mut store = env.as_store_mut();
    let Some(message) = with_loader(|loader| loader.dl_error.take()) else {
        return 0;
    };
    let result = (|| -> Fallible<i32> {
        let previous = with_loader(|loader| loader.dl_error_buffer);
        call_i32(&mut store, "free", &[Value::I32(previous)])?;
        let mut bytes = message.into_bytes();
        bytes.push(0);
        let buffer = call_i32(&mut store, "malloc", &[Value::I32(bytes.len() as i32)])?;
        with_loader(|loader| {
            loader.dl_error_buffer = buffer;
            loader.memory.view(&store).write(buffer as u32 as u64, &bytes).map_err(text)
        })?;
        Ok(buffer)
    })();
    result.unwrap_or(0)
}

fn dlclose(_env: FunctionEnvMut<()>, _handle: i32) -> i32 {
    0
}

// ── libffi: calls and closures with signatures made at run time (see ffi.rs) ─

impl Loader {
    /// One of the modules of ffi.rs, linked to the program's memory and table.
    fn ffi_instance(&self, store: &mut impl AsStoreMut, module: &Module, constants: &[(&str, i32)]) -> Fallible<Function> {
        let mut imports = Imports::new();
        imports.define("env", "memory", self.memory.clone());
        imports.define("env", "__indirect_function_table", self.table.clone());
        imports.define("env", "__stack_pointer", self.stack_pointer.clone());
        for &(name, value) in constants {
            imports.define("env", name, Global::new(store, Value::I32(value)));
        }
        let instance = Instance::new(store, module, &imports).map_err(text)?;
        instance.exports.get_function("f").cloned().map_err(text)
    }
}

/// The address of the function that calls with this signature, or 0 if the engine
/// refuses the signature (too many parameters): libffi reports that.
fn ffi_caller(mut env: FunctionEnvMut<()>, signature: i32) -> i32 {
    let mut store = env.as_store_mut();
    with_loader(|loader| {
        let result = (|| -> Fallible<u32> {
            let signature = loader.read_string(&store, signature)?;
            if let Some(&slot) = loader.ffi_callers.get(&signature) {
                return Ok(slot);
            }
            let bytes = super::ffi::caller(&signature).ok_or("bad signature")?;
            let module = Module::new(&store, bytes).map_err(text)?;
            let call = loader.ffi_instance(&mut store, &module, &[])?;
            let slot = loader.table.grow(&mut store, 1, Value::FuncRef(Some(call))).map_err(text)?;
            loader.ffi_callers.insert(signature, slot);
            Ok(slot)
        })();
        result.unwrap_or(0) as i32
    })
}

fn ffi_closure_alloc(mut env: FunctionEnvMut<()>) -> i32 {
    let mut store = env.as_store_mut();
    with_loader(|loader| {
        let slot = loader.ffi_free_slots.pop().or_else(|| loader.table.grow(&mut store, 1, Value::FuncRef(None)).ok());
        slot.unwrap_or(0) as i32
    })
}

/// Makes table slot `code` a function of the signature that calls `enter(values, result, data)`.
fn ffi_closure_prepare(mut env: FunctionEnvMut<()>, code: i32, signature: i32, enter: i32, data: i32) -> i32 {
    let mut store = env.as_store_mut();
    with_loader(|loader| {
        let result = (|| -> Fallible<()> {
            let signature = loader.read_string(&store, signature)?;
            if !loader.ffi_closures.contains_key(&signature) {
                let bytes = super::ffi::closure(&signature).ok_or("bad signature")?;
                let module = Module::new(&store, bytes).map_err(text)?;
                loader.ffi_closures.insert(signature.clone(), module);
            }
            let module = loader.ffi_closures[&signature].clone();
            let function = loader.ffi_instance(&mut store, &module, &[("enter", enter), ("data", data)])?;
            loader.table.set(&mut store, code as u32, Value::FuncRef(Some(function))).map_err(text)
        })();
        result.is_ok() as i32
    })
}

fn ffi_closure_free(mut env: FunctionEnvMut<()>, code: i32) {
    let mut store = env.as_store_mut();
    with_loader(|loader| {
        if loader.table.set(&mut store, code as u32, Value::FuncRef(None)).is_ok() {
            loader.ffi_free_slots.push(code as u32);
        }
    });
}

// ── Entry points ────────────────────────────────────────────────────────────

/// Lays out, links and initializes `program` and the libraries it needs, and tells WASI
/// which memory they share. The caller then calls the returned instance's `_start`, and
/// `finish` once the program has ended.
pub fn instantiate(
    store: &mut Store,
    program: Module,
    wasi: &mut WasiFunctionEnv,
    wasi_imports: Imports,
    fs: Arc<dyn FileSystem + Send + Sync>,
) -> Result<Instance, RuntimeError> {
    instantiate_program(store, program, wasi, wasi_imports, fs).map_err(|error| {
        finish();
        RuntimeError::new(format!("Dynamic loader: {error}"))
    })
}

/// Drops the loader's state, and with it every loaded library.
pub fn finish() {
    LOADER.with(|slot| slot.borrow_mut().take());
}

fn instantiate_program(
    store: &mut Store,
    program: Module,
    wasi: &mut WasiFunctionEnv,
    wasi_imports: Imports,
    fs: Arc<dyn FileSystem + Send + Sync>,
) -> Fallible<Instance> {
    let unit = FunctionEnv::new(store, ());
    let host_functions = HashMap::from([
        ("dlopen".to_string(), Function::new_typed_with_env(store, &unit, dlopen)),
        ("dlsym".to_string(), Function::new_typed_with_env(store, &unit, dlsym)),
        ("dlerror".to_string(), Function::new_typed_with_env(store, &unit, dlerror)),
        ("dlclose".to_string(), Function::new_typed_with_env(store, &unit, dlclose)),
        ("__wasm_ffi_caller".to_string(), Function::new_typed_with_env(store, &unit, ffi_caller)),
        ("__wasm_ffi_closure_alloc".to_string(), Function::new_typed_with_env(store, &unit, ffi_closure_alloc)),
        ("__wasm_ffi_closure_prepare".to_string(), Function::new_typed_with_env(store, &unit, ffi_closure_prepare)),
        ("__wasm_ffi_closure_free".to_string(), Function::new_typed_with_env(store, &unit, ffi_closure_free)),
    ]);
    if let Some(provided) = provides(&program) {
        return instantiate_host(store, program, wasi, wasi_imports, fs, host_functions, provided);
    }
    let memory = Memory::new(store, MemoryType::new(1, None, false)).map_err(text)?;
    let table = Table::new(store, TableType::new(Type::FuncRef, 1, None), Value::FuncRef(None)).map_err(text)?;
    let stack_pointer = Global::new_mut(store, Value::I32(0));
    let mut loader = Loader::new(fs, host_functions, wasi_imports, memory, table, stack_pointer);

    // Memory layout: an unused first page, the stack, each module's data
    // back to back, then the heap, which libc grows on demand.
    loader.add(PROGRAM, program)?;
    let mut added = vec![0];
    let needed = loader.libraries[0].info.needed.clone();
    for name in needed {
        added.extend(loader.discover(store, &name)?);
    }
    let stack_low = PAGE;
    let stack_high = stack_low + STACK_SIZE;
    let mut next = stack_high;
    let mut pages = 0;
    for &index in &added {
        let library = &mut loader.libraries[index];
        library.memory_base = align_up(next, library.info.memory_align);
        next = library.memory_base + library.info.memory_size;
        pages = pages.max(library.info.memory_pages);
    }
    let heap_base = align_up(next, 16);
    let pages = pages.max(heap_base.div_ceil(PAGE) + 1);
    loader.memory.grow(store, pages - 1).map_err(text)?;
    loader.stack_pointer.set(store, Value::I32(stack_high as i32)).map_err(text)?;
    for (name, address) in [
        ("__stack_low", stack_low),
        ("__stack_high", stack_high),
        ("__heap_base", heap_base),
        ("__heap_end", pages * PAGE),
    ] {
        loader.loader_symbols.insert(name.to_string(), address);
    }

    let pending = loader.link(store, &added)?;
    let instance = loader.libraries[0].instance.clone().expect("program is instantiated");
    let (memory, table) = (loader.memory.clone(), loader.table.clone());
    LOADER.with(|slot| *slot.borrow_mut() = Some(loader));

    // WASI is told which memory to use: the program imports its memory and exports none.
    let handles = WasiModuleInstanceHandles::new(memory, store, instance.clone(), Some(table));
    wasi.initialize_handles_and_layout(store, instance.clone(), WasiModuleTreeHandles::Static(handles), None, true)
        .map_err(text)?;
    // Data relocations, then constructors: they may already make WASI calls.
    for function in pending {
        function.call(store, &[]).map_err(text)?;
    }
    Ok(instance)
}

/// Runs a fixed-address program that hosts shared libraries: it is instantiated as any
/// WASI program is, and the loader then serves its dlopen from what it exports.
fn instantiate_host(
    store: &mut Store,
    program: Module,
    wasi: &mut WasiFunctionEnv,
    wasi_imports: Imports,
    fs: Arc<dyn FileSystem + Send + Sync>,
    host_functions: HashMap<String, Function>,
    provided: HashSet<String>,
) -> Fallible<Instance> {
    let mut imports = wasi_imports.clone();
    for import in program.imports() {
        if import.module() == "env" {
            let function = host_functions.get(import.name()).ok_or_else(|| format!("undefined symbol: {}", import.name()))?;
            imports.define("env", import.name(), function.clone());
        }
    }
    let instance = Instance::new(store, &program, &imports).map_err(text)?;
    let memory = instance.exports.get_memory("memory").map_err(text)?.clone();
    let table = instance.exports.get_table("__indirect_function_table").map_err(text)?.clone();
    let stack_pointer = instance.exports.get_global("__stack_pointer").map_err(text)?.clone();
    let mut loader = Loader::new(fs, host_functions, wasi_imports, memory, table, stack_pointer);
    loader.provided = provided;
    loader.add(PROGRAM, program)?;
    loader.libraries[0].instance = Some(instance.clone());
    LOADER.with(|slot| *slot.borrow_mut() = Some(loader));
    wasi.initialize(store, instance.clone()).map_err(text)?;
    Ok(instance)
}

impl Loader {
    fn new(
        fs: Arc<dyn FileSystem + Send + Sync>,
        host_functions: HashMap<String, Function>,
        wasi: Imports,
        memory: Memory,
        table: Table,
        stack_pointer: Global,
    ) -> Self {
        Loader {
            fs,
            libraries: Vec::new(),
            definers: HashMap::new(),
            host_functions,
            loader_symbols: HashMap::new(),
            got: HashMap::new(),
            unresolved_got: Vec::new(),
            table_slots: HashMap::new(),
            provided: HashSet::new(),
            program_slots: None,
            memory,
            table,
            stack_pointer,
            wasi,
            ffi_callers: HashMap::new(),
            ffi_closures: HashMap::new(),
            ffi_free_slots: Vec::new(),
            tags: HashMap::new(),
            dl_error: None,
            dl_error_buffer: 0,
        }
    }
}
