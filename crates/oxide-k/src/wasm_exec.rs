//! # `wasmtime`-backed Wasm executor
//!
//! Available under the `wasmtime-runtime` feature flag.
//!
//! [`WasmExecutor`] loads a `.wasm` artefact off disk (typically a
//! `oxide-compress` build), instantiates it inside a fresh `wasmtime::Store`,
//! and exposes the exported functions as plain async callables on the
//! kernel.
//!
//! Two convenience entry points ship today:
//!
//! * [`WasmExecutor::call_i32_to_i32`] — invokes an exported
//!   `fn(x: i32) -> i32` such as the `oxide-compress` `add_one` smoke test.
//! * [`WasmExecutor::list_exports`] — enumerates exported function names so
//!   higher-level dispatchers can route calls dynamically.
//!
//! * [`WasmExecutor::call_json`] — JSON in / JSON out through guest linear
//!   memory (`alloc` / `free` / `oxide_invoke`).
//!
//! ## Limits
//!
//! The guest gets no imports, so it cannot reach files, the network or host
//! functions. On top of that every executor enforces [`WasmLimits`]:
//!
//! * **CPU** — wasmtime fuel. Each host-initiated call (and instantiation,
//!   which runs the guest's start function) starts with a fresh budget of
//!   [`WasmLimits::fuel`]; a guest that runs out traps and the call returns
//!   an error instead of hanging the caller.
//! * **Memory** — linear memory may not grow past
//!   [`WasmLimits::max_memory_bytes`]; a module whose initial memory is larger
//!   fails to instantiate, and `memory.grow` past the cap returns `-1` to the
//!   guest.
//! * **Pointers** — every pointer / length the guest hands back is range-checked
//!   against its memory; a bad one is an error, never a host panic.
//!
//! The plain calls are synchronous and hold a lock on the instance. From
//! async code use [`WasmExecutor::call_i32_to_i32_async`] /
//! [`WasmExecutor::call_json_async`] (on an `Arc<WasmExecutor>`), which run
//! the guest on Tokio's blocking thread pool so a long guest call cannot
//! block a runtime thread; the fuel budget bounds how long that blocking
//! thread can be held.

#![cfg(feature = "wasmtime-runtime")]

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use wasmtime::{
    Config, Engine, Instance, Memory, Module, Store, StoreLimits, StoreLimitsBuilder, TypedFunc,
};

use crate::error::{KernelError, Result};

/// Resource limits applied to a guest. See the [module docs](self).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WasmLimits {
    /// Fuel (roughly: executed wasm instructions) available to instantiation
    /// and to each host-initiated call.
    pub fuel: u64,
    /// Upper bound, in bytes, for the guest's linear memory.
    pub max_memory_bytes: usize,
}

impl WasmLimits {
    /// Default fuel per call: one billion units, on the order of a second or
    /// two of tight-loop guest work on current hardware.
    pub const DEFAULT_FUEL: u64 = 1_000_000_000;
    /// Default linear-memory cap: 64 MiB.
    pub const DEFAULT_MAX_MEMORY_BYTES: usize = 64 * 1024 * 1024;
}

impl Default for WasmLimits {
    fn default() -> Self {
        Self {
            fuel: Self::DEFAULT_FUEL,
            max_memory_bytes: Self::DEFAULT_MAX_MEMORY_BYTES,
        }
    }
}

/// Store + instance, kept under one lock so they cannot get out of step.
struct Guest {
    store: Store<StoreLimits>,
    instance: Instance,
}

/// Wraps a wasmtime [`Module`] + [`Store`] + [`Instance`] under a single
/// handle, with CPU and memory limits (see [`WasmLimits`]).
pub struct WasmExecutor {
    engine: Engine,
    module: Module,
    limits: WasmLimits,
    guest: Mutex<Guest>,
}

impl WasmExecutor {
    /// Load `.wasm` bytes from disk, with the default [`WasmLimits`].
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self> {
        let bytes = std::fs::read(path.as_ref()).map_err(|e| {
            KernelError::Other(anyhow::anyhow!(
                "failed to read wasm artefact {}: {e}",
                path.as_ref().display()
            ))
        })?;
        Self::from_bytes(&bytes)
    }

    /// Build an executor from raw `.wasm` bytes, with the default
    /// [`WasmLimits`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        Self::from_bytes_with_limits(bytes, WasmLimits::default())
    }

    /// Build an executor from raw `.wasm` bytes with explicit limits.
    ///
    /// # Errors
    ///
    /// Fails if the module is invalid, needs imports, declares more initial
    /// memory than `limits.max_memory_bytes`, or its start function runs out
    /// of fuel.
    pub fn from_bytes_with_limits(bytes: &[u8], limits: WasmLimits) -> Result<Self> {
        let mut config = Config::new();
        config.consume_fuel(true);
        let engine = Engine::new(&config).map_err(to_kernel)?;
        let module = Module::new(&engine, bytes).map_err(to_kernel)?;

        let store_limits = StoreLimitsBuilder::new()
            .memory_size(limits.max_memory_bytes)
            .build();
        let mut store = Store::new(&engine, store_limits);
        store.limiter(|limits| limits);
        store.set_fuel(limits.fuel).map_err(to_kernel)?;

        let instance = Instance::new(&mut store, &module, &[]).map_err(to_kernel)?;
        Ok(Self {
            engine,
            module,
            limits,
            guest: Mutex::new(Guest { store, instance }),
        })
    }

    /// The limits this executor enforces.
    pub fn limits(&self) -> WasmLimits {
        self.limits
    }

    /// Lock the guest and give it a fresh fuel budget for one host call.
    fn begin_call(&self) -> Result<MutexGuard<'_, Guest>> {
        // Nothing in this module panics while holding the lock, but a
        // poisoned lock must still not turn into a second panic.
        let mut guest = self
            .guest
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guest.store.set_fuel(self.limits.fuel).map_err(to_kernel)?;
        Ok(guest)
    }

    /// Enumerate exported function names.
    pub fn list_exports(&self) -> Vec<String> {
        self.module
            .exports()
            .filter_map(|e| match e.ty() {
                wasmtime::ExternType::Func(_) => Some(e.name().to_string()),
                _ => None,
            })
            .collect()
    }

    /// Invoke `name(x: i32) -> i32`.
    ///
    /// # Errors
    ///
    /// Returns an error if the export is missing or has another type, or if
    /// the guest traps (including running out of fuel).
    pub fn call_i32_to_i32(&self, name: &str, arg: i32) -> Result<i32> {
        let mut guest = self.begin_call()?;
        let Guest { store, instance } = &mut *guest;
        let func: TypedFunc<i32, i32> = instance
            .get_typed_func::<i32, i32>(&mut *store, name)
            .map_err(|e| {
                KernelError::Other(anyhow::anyhow!(
                    "wasm export `{name}` is not (i32) -> i32: {e}"
                ))
            })?;
        func.call(&mut *store, arg).map_err(to_kernel)
    }

    /// Call a WASM guest method with JSON input and receive JSON output.
    ///
    /// The guest must export three symbols:
    /// - `alloc(size: i32) -> i32` — allocate `size` bytes, return pointer
    /// - `free(ptr: i32, size: i32)` — free a previous allocation
    /// - `oxide_invoke(method_ptr: i32, method_len: i32, input_ptr: i32, input_len: i32) -> i64`
    ///   — dispatch; the `i64` return packs output `ptr` (high 32 bits) and
    ///   `len` (low 32 bits).
    ///
    /// The whole exchange (both `alloc`s, `oxide_invoke`, the `free`s) shares
    /// one fuel budget of [`WasmLimits::fuel`].
    ///
    /// # Errors
    ///
    /// Returns [`KernelError::Other`] if any WASM call fails or runs out of
    /// fuel, a guest pointer / length is outside its memory, the method or
    /// input is too large for the 32-bit ABI, or the output bytes are not
    /// valid JSON. It never panics on guest-controlled values.
    pub fn call_json(&self, method: &str, input: &serde_json::Value) -> Result<serde_json::Value> {
        let mut guest = self.begin_call()?;
        let Guest { store, instance } = &mut *guest;

        // Resolve guest functions.
        let alloc: TypedFunc<i32, i32> = instance
            .get_typed_func::<i32, i32>(&mut *store, "alloc")
            .map_err(|e| KernelError::Other(anyhow::anyhow!("alloc export: {e}")))?;
        let free: TypedFunc<(i32, i32), ()> = instance
            .get_typed_func::<(i32, i32), ()>(&mut *store, "free")
            .map_err(|e| KernelError::Other(anyhow::anyhow!("free export: {e}")))?;
        let invoke: TypedFunc<(i32, i32, i32, i32), i64> = instance
            .get_typed_func::<(i32, i32, i32, i32), i64>(&mut *store, "oxide_invoke")
            .map_err(|e| KernelError::Other(anyhow::anyhow!("oxide_invoke export: {e}")))?;

        let memory = instance
            .get_memory(&mut *store, "memory")
            .ok_or_else(|| KernelError::Other(anyhow::anyhow!("no `memory` export")))?;

        // Serialize method name and input JSON.
        let method_bytes = method.as_bytes();
        let input_bytes = serde_json::to_vec(input).map_err(|e| KernelError::Other(e.into()))?;
        let method_len = abi_len(method_bytes.len(), "method")?;
        let input_len = abi_len(input_bytes.len(), "input")?;

        // Write method bytes into guest memory.
        let method_ptr = alloc
            .call(&mut *store, method_len)
            .map_err(|e| KernelError::Other(anyhow::anyhow!("alloc method: {e:?}")))?;
        write_guest(&memory, &mut *store, method_ptr, method_bytes, "method")?;

        // Write input bytes into guest memory.
        let input_ptr = alloc
            .call(&mut *store, input_len)
            .map_err(|e| KernelError::Other(anyhow::anyhow!("alloc input: {e:?}")))?;
        write_guest(&memory, &mut *store, input_ptr, &input_bytes, "input")?;

        // Call oxide_invoke.
        let result = invoke
            .call(&mut *store, (method_ptr, method_len, input_ptr, input_len))
            .map_err(|e| KernelError::Other(anyhow::anyhow!("oxide_invoke: {e:?}")))?;

        // Free input buffers.
        let _ = free.call(&mut *store, (method_ptr, method_len));
        let _ = free.call(&mut *store, (input_ptr, input_len));

        // Decode output: high 32 bits = ptr, low 32 bits = len. Both are
        // unsigned 32-bit wasm values; the casts below only reinterpret bits.
        let out_ptr = (result >> 32) as u32;
        let out_len = result as u32;

        let output_bytes = read_guest(&memory, &*store, out_ptr, out_len, "output")?;

        // Free output buffer.
        let _ = free.call(&mut *store, (out_ptr as i32, out_len as i32));

        let output = serde_json::from_slice(&output_bytes)
            .map_err(|e| KernelError::Other(anyhow::anyhow!("output JSON: {e}")))?;
        Ok(output)
    }

    /// Async form of [`Self::call_i32_to_i32`]: runs the guest on Tokio's
    /// blocking thread pool (`spawn_blocking`), so a long guest call never
    /// blocks a runtime worker thread. The executor is shared through an
    /// [`Arc`] because the blocking task must own a handle to it.
    ///
    /// The fuel budget still bounds the call; dropping the returned future
    /// does not stop a guest that is already running (it runs until it
    /// returns or runs out of fuel).
    ///
    /// # Errors
    ///
    /// As [`Self::call_i32_to_i32`], plus an error if the blocking task
    /// panics or the runtime is shutting down.
    pub async fn call_i32_to_i32_async(self: &Arc<Self>, name: &str, arg: i32) -> Result<i32> {
        let this = Arc::clone(self);
        let name = name.to_owned();
        run_blocking(move || this.call_i32_to_i32(&name, arg)).await
    }

    /// Async form of [`Self::call_json`], run on Tokio's blocking thread pool
    /// like [`Self::call_i32_to_i32_async`].
    ///
    /// # Errors
    ///
    /// As [`Self::call_json`], plus an error if the blocking task panics or
    /// the runtime is shutting down.
    pub async fn call_json_async(
        self: &Arc<Self>,
        method: &str,
        input: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let this = Arc::clone(self);
        let method = method.to_owned();
        run_blocking(move || this.call_json(&method, &input)).await
    }

    /// Underlying wasmtime engine, for callers that want to share it with
    /// other modules.
    pub fn engine(&self) -> &Engine {
        &self.engine
    }
}

/// Run a synchronous guest call on the blocking thread pool.
async fn run_blocking<T, F>(f: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| KernelError::Other(anyhow::anyhow!("wasm call task: {e}")))?
}

fn to_kernel(err: impl std::fmt::Debug) -> KernelError {
    // `{:?}` keeps the trap cause (e.g. "all fuel consumed") that `{}` drops.
    KernelError::Other(anyhow::anyhow!("wasmtime: {err:?}"))
}

fn oob(what: &str, ptr: u32, len: usize, mem_len: usize) -> KernelError {
    KernelError::Other(anyhow::anyhow!(
        "{what} out of bounds: guest pointer {ptr} + length {len} exceeds memory size {mem_len}"
    ))
}

/// A host buffer length as the `i32` the guest ABI takes.
fn abi_len(len: usize, what: &str) -> Result<i32> {
    i32::try_from(len).map_err(|_| {
        KernelError::Other(anyhow::anyhow!(
            "{what} is {len} bytes, too large for the 32-bit guest ABI"
        ))
    })
}

/// Copy `bytes` into guest memory at `ptr` (an `i32` from the guest, read as
/// the unsigned 32-bit address it is). Errors instead of panicking when the
/// range is not inside the memory.
fn write_guest(
    memory: &Memory,
    store: &mut Store<StoreLimits>,
    ptr: i32,
    bytes: &[u8],
    what: &str,
) -> Result<()> {
    let ptr = ptr as u32;
    let mem = memory.data_mut(store);
    let mem_len = mem.len();
    let start = ptr as usize;
    start
        .checked_add(bytes.len())
        .and_then(|end| mem.get_mut(start..end))
        .ok_or_else(|| oob(what, ptr, bytes.len(), mem_len))?
        .copy_from_slice(bytes);
    Ok(())
}

/// Copy `len` bytes out of guest memory at `ptr`, with the same checks as
/// [`write_guest`].
fn read_guest(
    memory: &Memory,
    store: &Store<StoreLimits>,
    ptr: u32,
    len: u32,
    what: &str,
) -> Result<Vec<u8>> {
    let mem = memory.data(store);
    let (start, len) = (ptr as usize, len as usize);
    start
        .checked_add(len)
        .and_then(|end| mem.get(start..end))
        .map(<[u8]>::to_vec)
        .ok_or_else(|| oob(what, ptr, len, mem.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hand-rolled WAT for `(i32) -> i32` add-one. Avoids needing a separate
    /// pre-built `.wasm` fixture.
    fn add_one_wat() -> Vec<u8> {
        wat::parse_str(
            r#"
            (module
              (func (export "add_one") (param i32) (result i32)
                local.get 0
                i32.const 1
                i32.add))
            "#,
        )
        .expect("valid wat")
    }

    #[test]
    fn executor_can_run_pure_i32_function() {
        let bytes = add_one_wat();
        let exec = WasmExecutor::from_bytes(&bytes).unwrap();
        assert_eq!(exec.list_exports(), vec!["add_one".to_string()]);
        assert_eq!(exec.call_i32_to_i32("add_one", 41).unwrap(), 42);
    }

    #[test]
    fn missing_export_errors() {
        let exec = WasmExecutor::from_bytes(&add_one_wat()).unwrap();
        let err = exec.call_i32_to_i32("nope", 1).unwrap_err();
        assert!(format!("{err}").contains("nope"));
    }

    /// WAT module that implements the full oxide_invoke ABI.
    /// It echoes `{"echo": <input>}` back to the host via linear memory.
    fn echo_abi_wat() -> Vec<u8> {
        // The module uses a static 64 KB memory page.
        // alloc: returns a fixed output region starting at offset 4096.
        // We use a simple bump strategy: alloc always gives sequential regions.
        // For this test the payloads are tiny so there's no collision.
        wat::parse_str(
            r#"
            (module
              (memory (export "memory") 2)

              ;; Bump allocator: ptr stored at byte 0 (i32), initial = 256
              (func (export "alloc") (param $size i32) (result i32)
                (local $ptr i32)
                ;; read current bump ptr (stored at address 0)
                (local.set $ptr (i32.load (i32.const 0)))
                ;; if zero, initialise to 256
                (if (i32.eqz (local.get $ptr))
                  (then (local.set $ptr (i32.const 256)))
                )
                ;; store advanced ptr
                (i32.store (i32.const 0) (i32.add (local.get $ptr) (local.get $size)))
                ;; return old ptr
                (local.get $ptr)
              )

              ;; free is a no-op in this bump allocator
              (func (export "free") (param $ptr i32) (param $size i32))

              ;; oxide_invoke: writes {"ok":true} into memory and returns ptr<<32|len
              (func (export "oxide_invoke")
                    (param $mp i32) (param $ml i32)
                    (param $ip i32) (param $il i32)
                    (result i64)
                (local $out_ptr i32)
                (local $payload_len i32)
                ;; static output: write `{"ok":true}` at address 8192
                ;; 0x7b = '{', 0x22 = '"', 0x6f='o',0x6b='k',0x22='"',0x3a=':',
                ;; 0x74='t',0x72='r',0x75='u',0x65='e',0x7d='}'  = 11 bytes
                (i32.store8 (i32.const 8192) (i32.const 123))  ;; {
                (i32.store8 (i32.const 8193) (i32.const 34))   ;; "
                (i32.store8 (i32.const 8194) (i32.const 111))  ;; o
                (i32.store8 (i32.const 8195) (i32.const 107))  ;; k
                (i32.store8 (i32.const 8196) (i32.const 34))   ;; "
                (i32.store8 (i32.const 8197) (i32.const 58))   ;; :
                (i32.store8 (i32.const 8198) (i32.const 116))  ;; t
                (i32.store8 (i32.const 8199) (i32.const 114))  ;; r
                (i32.store8 (i32.const 8200) (i32.const 117))  ;; u
                (i32.store8 (i32.const 8201) (i32.const 101))  ;; e
                (i32.store8 (i32.const 8202) (i32.const 125))  ;; }
                (local.set $out_ptr (i32.const 8192))
                (local.set $payload_len (i32.const 11))
                ;; return (ptr << 32) | len  as i64
                (i64.or
                  (i64.shl (i64.extend_i32_u (local.get $out_ptr)) (i64.const 32))
                  (i64.extend_i32_u (local.get $payload_len))
                )
              )
            )
            "#,
        )
        .expect("valid echo ABI wat")
    }

    #[test]
    fn call_json_round_trips_via_abi() {
        let bytes = echo_abi_wat();
        let exec = WasmExecutor::from_bytes(&bytes).unwrap();
        let result = exec
            .call_json("echo", &serde_json::json!({"hello": "world"}))
            .unwrap();
        assert_eq!(result["ok"], serde_json::Value::Bool(true));
    }

    // -------------------------------------------------------------------
    // Limits (S-09)
    // -------------------------------------------------------------------

    const SMALL: WasmLimits = WasmLimits {
        fuel: 100_000,
        max_memory_bytes: 4 * 65_536,
    };

    #[test]
    fn guest_infinite_loop_is_stopped() {
        let bytes = wat::parse_str(
            r#"
            (module
              (func (export "spin") (param i32) (result i32)
                (loop $l (br $l))
                unreachable)
              (func (export "add_one") (param i32) (result i32)
                local.get 0
                i32.const 1
                i32.add))
            "#,
        )
        .unwrap();
        let exec = WasmExecutor::from_bytes_with_limits(&bytes, SMALL).unwrap();
        let err = exec.call_i32_to_i32("spin", 0).unwrap_err();
        assert!(format!("{err}").contains("fuel"), "got: {err}");

        // The executor is still usable: the next call gets a fresh budget.
        assert_eq!(exec.call_i32_to_i32("add_one", 1).unwrap(), 2);
    }

    #[test]
    fn infinite_loop_with_default_limits_is_stopped() {
        let bytes = wat::parse_str(
            r#"(module (func (export "spin") (param i32) (result i32)
                 (loop $l (br $l)) unreachable))"#,
        )
        .unwrap();
        let exec = WasmExecutor::from_bytes(&bytes).unwrap();
        assert_eq!(exec.limits(), WasmLimits::default());
        assert!(exec.call_i32_to_i32("spin", 0).is_err());
    }

    #[test]
    fn infinite_loop_in_start_function_is_stopped() {
        let bytes = wat::parse_str(
            r#"
            (module
              (func $start (loop $l (br $l)))
              (start $start))
            "#,
        )
        .unwrap();
        assert!(WasmExecutor::from_bytes_with_limits(&bytes, SMALL).is_err());
    }

    #[test]
    fn infinite_loop_in_oxide_invoke_is_stopped() {
        let bytes = wat::parse_str(
            r#"
            (module
              (memory (export "memory") 1)
              (func (export "alloc") (param i32) (result i32) (i32.const 1024))
              (func (export "free") (param i32 i32))
              (func (export "oxide_invoke") (param i32 i32 i32 i32) (result i64)
                (loop $l (br $l))
                unreachable))
            "#,
        )
        .unwrap();
        let exec = WasmExecutor::from_bytes_with_limits(&bytes, SMALL).unwrap();
        let err = exec.call_json("m", &serde_json::json!({})).unwrap_err();
        assert!(format!("{err}").contains("fuel"), "got: {err}");
    }

    /// A guest whose `alloc` returns `alloc_ptr` and whose `oxide_invoke`
    /// returns the packed i64 `ret`.
    fn hostile_abi_wat(alloc_ptr: i32, ret: i64) -> Vec<u8> {
        wat::parse_str(format!(
            r#"
            (module
              (memory (export "memory") 1)
              (func (export "alloc") (param i32) (result i32) (i32.const {alloc_ptr}))
              (func (export "free") (param i32 i32))
              (func (export "oxide_invoke") (param i32 i32 i32 i32) (result i64)
                (i64.const {ret})))
            "#
        ))
        .unwrap()
    }

    #[test]
    fn guest_out_of_bounds_alloc_pointer_is_an_error() {
        // -1 (0xFFFF_FFFF), a pointer just past the end, and one whose range
        // straddles the end of the 64 KiB memory.
        for ptr in [-1, i32::MIN, 65_536, 65_535] {
            let exec = WasmExecutor::from_bytes(&hostile_abi_wat(ptr, 0)).unwrap();
            let err = exec
                .call_json("method", &serde_json::json!({"a": 1}))
                .unwrap_err();
            assert!(format!("{err}").contains("out of bounds"), "{ptr}: {err}");
            // No panic, no poisoned lock: the executor still answers.
            assert!(exec.call_json("method", &serde_json::json!(1)).is_err());
        }
    }

    #[test]
    fn guest_out_of_bounds_output_is_an_error() {
        for ret in [
            -1_i64,                         // ptr = len = 0xFFFF_FFFF
            (0xFFFF_FFFF_i64 << 32) | 16,   // ptr at 4 GiB - 1
            (1024_i64 << 32) | 0xFFFF_FFFF, // in-range ptr, huge len
            (65_530_i64 << 32) | 16,        // straddles the end
        ] {
            let exec = WasmExecutor::from_bytes(&hostile_abi_wat(1024, ret)).unwrap();
            let err = exec
                .call_json("method", &serde_json::json!({"a": 1}))
                .unwrap_err();
            assert!(format!("{err}").contains("out of bounds"), "{ret}: {err}");
        }
    }

    #[test]
    fn initial_memory_over_the_cap_is_rejected() {
        // 8 pages = 512 KiB > the 256 KiB cap in `SMALL`.
        let bytes = wat::parse_str(r#"(module (memory (export "memory") 8))"#).unwrap();
        assert!(WasmExecutor::from_bytes_with_limits(&bytes, SMALL).is_err());
        // Fits under the default 64 MiB cap.
        assert!(WasmExecutor::from_bytes(&bytes).is_ok());
    }

    #[test]
    fn memory_growth_past_the_cap_is_refused() {
        // `grow(n)` returns the old size in pages, or -1 when refused.
        let bytes = wat::parse_str(
            r#"
            (module
              (memory (export "memory") 1)
              (func (export "grow") (param i32) (result i32)
                (memory.grow (local.get 0))))
            "#,
        )
        .unwrap();
        let exec = WasmExecutor::from_bytes_with_limits(&bytes, SMALL).unwrap();
        assert_eq!(
            exec.call_i32_to_i32("grow", 3).unwrap(),
            1,
            "1 -> 4 pages fits"
        );
        assert_eq!(
            exec.call_i32_to_i32("grow", 1).unwrap(),
            -1,
            "5 pages does not"
        );

        let exec = WasmExecutor::from_bytes(&bytes).unwrap();
        // Default cap is 64 MiB = 1024 pages.
        assert_eq!(exec.call_i32_to_i32("grow", 2000).unwrap(), -1);
    }

    // -------------------------------------------------------------------
    // Async entry points (S-30)
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn async_calls_return_the_same_results() {
        let exec = Arc::new(WasmExecutor::from_bytes(&add_one_wat()).unwrap());
        assert_eq!(exec.call_i32_to_i32_async("add_one", 41).await.unwrap(), 42);
        assert!(exec.call_i32_to_i32_async("nope", 1).await.is_err());

        let exec = Arc::new(WasmExecutor::from_bytes(&echo_abi_wat()).unwrap());
        let out = exec
            .call_json_async("echo", serde_json::json!({"hello": "world"}))
            .await
            .unwrap();
        assert_eq!(out["ok"], serde_json::Value::Bool(true));
    }

    /// On a single-threaded runtime a synchronous guest call would stall
    /// every other task until it returns. The async entry point must leave
    /// the runtime thread free: a 20 ms timer fires while the guest spins.
    #[tokio::test(flavor = "current_thread")]
    async fn long_async_call_does_not_block_the_runtime_thread() {
        let bytes = wat::parse_str(
            r#"(module (func (export "spin") (param i32) (result i32)
                 (loop $l (br $l)) unreachable))"#,
        )
        .unwrap();
        let limits = WasmLimits {
            fuel: 300_000_000,
            ..WasmLimits::default()
        };
        let exec = Arc::new(WasmExecutor::from_bytes_with_limits(&bytes, limits).unwrap());

        let call = exec.call_i32_to_i32_async("spin", 0);
        tokio::pin!(call);
        let timer_first = tokio::select! {
            biased;
            _ = &mut call => false,
            _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => true,
        };
        assert!(timer_first, "the guest call blocked the runtime thread");

        // The fuel budget still stops the guest.
        let err = call.await.unwrap_err();
        assert!(format!("{err}").contains("fuel"), "got: {err}");
    }
}
