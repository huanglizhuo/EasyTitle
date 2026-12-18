use std::ffi::CString;

const GIB: u64 = 1024 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryInfo {
    pub total_bytes: u64,
    pub avail_bytes: u64,
    pub gpu_budget: u64,
}

pub fn memory_info() -> Option<MemoryInfo> {
    platform_memory_info().map(|(total_bytes, avail_bytes)| MemoryInfo {
        total_bytes,
        avail_bytes,
        gpu_budget: (total_bytes as f64 * 0.66) as u64,
    })
}

pub fn recommended_asr_concurrency(asr_model_bytes: u64, with_mt_resident: bool) -> usize {
    let Some(info) = memory_info() else {
        return 1;
    };
    recommended_for_memory(
        info.total_bytes,
        info.avail_bytes,
        asr_model_bytes,
        with_mt_resident,
    )
}

pub fn recommended_for_memory(
    total_bytes: u64,
    avail_bytes: u64,
    asr_model_bytes: u64,
    with_mt_resident: bool,
) -> usize {
    if total_bytes <= 16 * GIB {
        return 1;
    }
    let gpu_budget = (total_bytes as f64 * 0.66) as u64;
    let usable = avail_bytes.min(gpu_budget);
    let reserve = 5 * GIB + if with_mt_resident { 3 * GIB } else { 0 };
    let per_asr = ((asr_model_bytes as f64) * 1.6) as u64;
    let per_asr = per_asr.max(3_800 * MIB);
    (usable.saturating_sub(reserve) / per_asr).clamp(1, 3) as usize
}

#[cfg(target_os = "macos")]
fn platform_memory_info() -> Option<(u64, u64)> {
    use std::mem::size_of;
    use std::os::raw::{c_char, c_int, c_uint, c_void};

    type KernReturn = c_int;
    type MachPort = c_uint;
    type HostFlavor = c_int;
    type HostInfo = *mut c_int;
    type MachMsgTypeNumber = c_uint;

    #[repr(C)]
    #[derive(Default)]
    struct VmStatistics64 {
        free_count: c_uint,
        active_count: c_uint,
        inactive_count: c_uint,
        wire_count: c_uint,
        zero_fill_count: u64,
        reactivations: u64,
        pageins: u64,
        pageouts: u64,
        faults: u64,
        cow_faults: u64,
        lookups: u64,
        hits: u64,
        purges: u64,
        purgeable_count: c_uint,
        speculative_count: c_uint,
        decompressions: u64,
        compressions: u64,
        swapins: u64,
        swapouts: u64,
        compressor_page_count: c_uint,
        throttled_count: c_uint,
        external_page_count: c_uint,
        internal_page_count: c_uint,
        total_uncompressed_pages_in_compressor: u64,
    }

    unsafe extern "C" {
        fn sysctlbyname(
            name: *const c_char,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *mut c_void,
            newlen: usize,
        ) -> c_int;
        fn mach_host_self() -> MachPort;
        fn host_statistics64(
            host: MachPort,
            flavor: HostFlavor,
            info: HostInfo,
            count: *mut MachMsgTypeNumber,
        ) -> KernReturn;
    }

    fn sysctl_u64(name: &str) -> Option<u64> {
        let name = CString::new(name).ok()?;
        let mut value = 0u64;
        let mut size = size_of::<u64>();
        let result = unsafe {
            sysctlbyname(
                name.as_ptr(),
                &mut value as *mut u64 as *mut c_void,
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        (result == 0 && size == size_of::<u64>()).then_some(value)
    }

    const HOST_VM_INFO64: HostFlavor = 4;
    let total = sysctl_u64("hw.memsize")?;
    let page_size = sysctl_u64("hw.pagesize")?;
    let mut stats = VmStatistics64::default();
    let mut count = (size_of::<VmStatistics64>() / size_of::<c_int>()) as MachMsgTypeNumber;
    let result = unsafe {
        host_statistics64(
            mach_host_self(),
            HOST_VM_INFO64,
            &mut stats as *mut VmStatistics64 as HostInfo,
            &mut count,
        )
    };
    if result != 0 {
        return None;
    }
    let pages = u64::from(stats.free_count)
        + u64::from(stats.inactive_count)
        + u64::from(stats.purgeable_count);
    Some((total, page_size.saturating_mul(pages)))
}

#[cfg(not(target_os = "macos"))]
fn platform_memory_info() -> Option<(u64, u64)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASR_MODEL: u64 = 2_313_732_064;

    #[test]
    fn memory_concurrency_covers_common_mac_sizes() {
        let cases = [
            (16, 12, false, 1),
            (24, 18, false, 2),
            (32, 24, false, 3),
            (64, 48, false, 3),
            (128, 96, false, 3),
        ];
        for (total_gb, avail_gb, with_mt, expected) in cases {
            assert_eq!(
                recommended_for_memory(total_gb * GIB, avail_gb * GIB, ASR_MODEL, with_mt),
                expected,
                "{total_gb} GB / {avail_gb} GB available"
            );
        }
    }

    #[test]
    fn resident_translation_model_reduces_budget() {
        assert_eq!(
            recommended_for_memory(32 * GIB, 14 * GIB, ASR_MODEL, false),
            2
        );
        assert_eq!(
            recommended_for_memory(32 * GIB, 14 * GIB, ASR_MODEL, true),
            1
        );
    }

    #[test]
    fn memory_calculation_has_safe_bounds() {
        assert_eq!(recommended_for_memory(64 * GIB, 0, ASR_MODEL, false), 1);
        assert_eq!(recommended_for_memory(64 * GIB, 48 * GIB, 0, false), 3);
        assert_eq!(
            recommended_for_memory(64 * GIB, 48 * GIB, u64::MAX, false),
            1
        );
        assert_eq!(recommended_for_memory(16 * GIB, u64::MAX, 0, false), 1);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_memory_info_is_plausible() {
        let info = memory_info().unwrap();
        assert!(info.total_bytes >= GIB);
        assert!(info.avail_bytes > 0);
        assert_eq!(info.gpu_budget, (info.total_bytes as f64 * 0.66) as u64);
    }
}
