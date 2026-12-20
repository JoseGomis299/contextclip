/// Hardware capacities used to recommend a Whisper model and backend.
pub struct Hardware {
    /// Installed physical memory in whole GiB, if known.
    pub ram_gib: Option<u64>,
    /// Logical threads available to the process.
    pub threads: usize,
    /// Total memory in whole MiB on the largest detected CUDA device, if known.
    pub vram_mib: Option<u64>,
}

/// Detects hardware without launching a shell or subprocess.
pub fn detect() -> Hardware {
    let threads = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    #[cfg(windows)]
    let (ram_gib, vram_mib) = (windows::ram_gib(), windows::vram_mib());
    #[cfg(not(windows))]
    let (ram_gib, vram_mib) = (None, None);

    Hardware {
        ram_gib,
        threads,
        vram_mib,
    }
}

impl Hardware {
    /// Recommends `turbo` only with sufficient known RAM, threads, and CUDA VRAM.
    pub fn model(&self) -> &'static str {
        match (self.ram_gib, self.threads, self.vram_mib) {
            (Some(16..), 8.., Some(4096..)) => "turbo",
            (Some(8..), 4.., _) => "small",
            _ => "tiny",
        }
    }

    /// Reports whether a CUDA device with measurable VRAM was detected.
    /// This does not guarantee that the Whisper CUDA backend can run.
    pub fn cuda(&self) -> bool {
        self.vram_mib.is_some_and(|vram| vram > 0)
    }
}

#[cfg(windows)]
mod windows {
    use std::ffi::{c_char, c_int, c_void};
    use std::ptr::{NonNull, null_mut};
    use std::sync::{OnceLock, mpsc};
    use std::time::Duration;

    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
    const CUDA_SUCCESS: c_int = 0;
    const MAX_CUDA_DEVICES: c_int = 64;
    const CUDA_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

    type FarProc = unsafe extern "system" fn() -> isize;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetPhysicallyInstalledSystemMemory(total_kib: *mut u64) -> i32;
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> Option<FarProc>;
        fn FreeLibrary(module: *mut c_void) -> i32;
    }

    pub(super) fn ram_gib() -> Option<u64> {
        let mut total_kib = 0;
        // SAFETY: The API receives writable storage for its single ULONGLONG output.
        let ok = unsafe { GetPhysicallyInstalledSystemMemory(&mut total_kib) };
        let gib = total_kib / (1024 * 1024);
        (ok != 0 && gib > 0).then_some(gib)
    }

    pub(super) fn vram_mib() -> Option<u64> {
        // A driver call cannot be cancelled safely. Cache even a timeout so repeated
        // detection cannot leave more than one probe thread waiting on the driver.
        static VRAM_MIB: OnceLock<Option<u64>> = OnceLock::new();
        *VRAM_MIB.get_or_init(|| {
            let (send, receive) = mpsc::sync_channel(1);
            std::thread::Builder::new()
                .name("cuda-hardware-probe".into())
                .spawn(move || {
                    let _ = send.send(probe_cuda_vram_mib());
                })
                .ok()?;
            receive.recv_timeout(CUDA_PROBE_TIMEOUT).ok().flatten()
        })
    }

    struct CudaDriver(NonNull<c_void>);

    impl CudaDriver {
        fn load() -> Option<Self> {
            let name: Vec<u16> = "nvcuda.dll\0".encode_utf16().collect();
            // SAFETY: `name` is NUL-terminated, and the reserved file handle is null.
            // Search only System32, not the current directory or PATH.
            let module = unsafe {
                LoadLibraryExW(name.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32)
            };
            NonNull::new(module).map(Self)
        }

        fn symbol(&self, name: &std::ffi::CStr) -> Option<FarProc> {
            // SAFETY: The module stays loaded through `self`, and `name` is NUL-terminated.
            unsafe { GetProcAddress(self.0.as_ptr(), name.as_ptr()) }
        }
    }

    impl Drop for CudaDriver {
        fn drop(&mut self) {
            // SAFETY: `self` owns this single loader reference, and all calls are finished.
            unsafe { FreeLibrary(self.0.as_ptr()) };
        }
    }

    fn probe_cuda_vram_mib() -> Option<u64> {
        let driver = CudaDriver::load()?;
        // SAFETY: These named CUDA Driver API exports use the system ABI on Windows.
        // Their signatures match the SDK, and `driver` outlives every call.
        let max_bytes = unsafe {
            let init: unsafe extern "system" fn(u32) -> c_int =
                std::mem::transmute(driver.symbol(c"cuInit")?);
            let device_count: unsafe extern "system" fn(*mut c_int) -> c_int =
                std::mem::transmute(driver.symbol(c"cuDeviceGetCount")?);
            let device_get: unsafe extern "system" fn(*mut c_int, c_int) -> c_int =
                std::mem::transmute(driver.symbol(c"cuDeviceGet")?);
            let total_mem: unsafe extern "system" fn(*mut usize, c_int) -> c_int =
                std::mem::transmute(driver.symbol(c"cuDeviceTotalMem_v2")?);

            let mut count = 0;
            if init(0) != CUDA_SUCCESS || device_count(&mut count) != CUDA_SUCCESS {
                return None;
            }
            let mut max_bytes = 0;
            for ordinal in 0..count.min(MAX_CUDA_DEVICES) {
                let mut device = 0;
                let mut bytes = 0;
                if device_get(&mut device, ordinal) == CUDA_SUCCESS
                    && total_mem(&mut bytes, device) == CUDA_SUCCESS
                {
                    // A single Whisper device cannot use the sum across GPUs.
                    max_bytes = max_bytes.max(bytes);
                }
            }
            max_bytes
        };
        let mib = (max_bytes as u64) / (1024 * 1024);
        (mib > 0).then_some(mib)
    }
}

#[cfg(test)]
mod tests {
    use super::{Hardware, detect};

    fn hardware(ram_gib: Option<u64>, threads: usize, vram_mib: Option<u64>) -> Hardware {
        Hardware { ram_gib, threads, vram_mib }
    }

    #[test]
    fn unknown_and_insufficient_resources_choose_tiny_without_cuda() {
        for h in [
            hardware(None, 16, Some(8192)),
            hardware(Some(64), 0, None),
            hardware(Some(7), 16, Some(8192)),
            hardware(Some(8), 3, Some(8192)),
            hardware(Some(8), 4, Some(0)),
        ] {
            assert_eq!(h.model(), if h.ram_gib == Some(8) && h.threads == 4 { "small" } else { "tiny" });
            assert_eq!(h.cuda(), h.vram_mib.is_some_and(|vram| vram > 0));
        }
    }

    #[test]
    fn small_requires_eight_gib_and_four_threads_but_not_gpu() {
        for h in [hardware(Some(8), 4, None), hardware(Some(15), 8, Some(4096)), hardware(Some(16), 7, Some(8192)), hardware(Some(16), 8, Some(4095))] {
            assert_eq!(h.model(), "small");
        }
        assert!(!hardware(Some(8), 4, None).cuda());
    }

    #[test]
    fn turbo_requires_sixteen_gib_eight_threads_and_four_gib_vram() {
        let h = hardware(Some(16), 8, Some(4096));
        assert_eq!(h.model(), "turbo");
        assert!(h.cuda());
    }

    #[test]
    fn detection_returns_a_positive_thread_count() {
        assert!(detect().threads >= 1);
    }
}
