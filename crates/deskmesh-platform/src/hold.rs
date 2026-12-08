//! Keeps DeskMesh's memory in RAM, so a computer short of memory never makes
//! the pointer wait while the system fetches DeskMesh back from swap.
//!
//! DeskMesh needs little memory, a few tens of MB, so holding it costs other
//! apps next to nothing. Each system allows a normal app a different amount:
//!
//! - **macOS** lets any app lock its own pages, but has no way to lock all of
//!   them at once. So the pages DeskMesh uses are found and locked, and looked
//!   for again every half minute for ones added since.
//! - **Windows** gives the process a guaranteed minimum of memory and runs it
//!   above normal priority. Both are open to normal users.
//! - **Linux** locks everything where the system allows unlimited locking.
//!   Most systems allow only a few MB, too little for DeskMesh, and there it is
//!   left as it is.

/// Holds DeskMesh's memory in RAM from now on, and notes in the log what was
/// done.
pub fn keep_in_memory() {
    imp::keep_in_memory();
}

#[cfg(target_os = "macos")]
use mac as imp;

#[cfg(target_os = "macos")]
mod mac {
    use std::collections::HashSet;
    use std::time::Duration;

    /// Never locks more than this, whatever happens.
    const MOST: u64 = 192 * 1024 * 1024;
    /// Regions bigger than this are address space set aside, not memory used.
    const BIGGEST_REGION: u64 = 1024 * 1024 * 1024;
    /// Pages asked about in one go.
    const PAGES_PER_QUERY: u64 = 4096;
    /// How often pages added since the last look are locked too.
    const LOOK_AGAIN: Duration = Duration::from_secs(30);

    const VM_REGION_BASIC_INFO_64: i32 = 9;
    const VM_PROT_READ: i32 = 1;
    const IN_USE: i32 = libc::VM_PAGE_QUERY_PAGE_PRESENT | libc::VM_PAGE_QUERY_PAGE_PAGED_OUT;

    /// `vm_region_basic_info_64` from `mach/vm_region.h`, packed to 4 bytes.
    #[repr(C, packed(4))]
    #[derive(Default)]
    struct RegionInfo {
        protection: i32,
        max_protection: i32,
        inheritance: u32,
        shared: u32,
        reserved: u32,
        offset: u64,
        behavior: i32,
        user_wired_count: u16,
    }

    const REGION_INFO_COUNT: u32 = (size_of::<RegionInfo>() / size_of::<i32>()) as u32;

    unsafe extern "C" {
        /// This process's own task port, which `mach_task_self()` reads.
        static mach_task_self_: libc::mach_port_t;
        fn mach_vm_region(
            task: libc::mach_port_t,
            address: *mut u64,
            size: *mut u64,
            flavor: i32,
            info: *mut i32,
            count: *mut u32,
            object_name: *mut libc::mach_port_t,
        ) -> i32;
        fn mach_vm_page_range_query(
            task: libc::mach_port_t,
            address: u64,
            size: u64,
            dispositions: u64,
            count: *mut u64,
        ) -> i32;
    }

    pub(super) fn keep_in_memory() {
        let mut holder = Holder::new();
        let held = holder.look();
        crate::note(format_args!(
            "{} MB of memory held in RAM",
            held.div_ceil(1024 * 1024)
        ));
        let _ = std::thread::Builder::new()
            .name("deskmesh-hold-memory".into())
            .spawn(move || {
                crate::deprioritize_this_thread();
                loop {
                    std::thread::sleep(LOOK_AGAIN);
                    holder.look();
                }
            });
    }

    pub(super) struct Holder {
        page: u64,
        /// Pages locked so far. Locking one twice would need it unlocked twice,
        /// and a page can only be locked so many times.
        locked: HashSet<u64>,
        total: u64,
    }

    impl Holder {
        pub(super) fn new() -> Self {
            // SAFETY: a plain query.
            let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            Self {
                page: u64::try_from(page).unwrap_or(16384).max(4096),
                locked: HashSet::new(),
                total: 0,
            }
        }

        /// Locks the pages in use that aren't locked yet. Returns how much is
        /// locked in all.
        pub(super) fn look(&mut self) -> u64 {
            // SAFETY: set before any Rust code runs, and never changed.
            let task = unsafe { mach_task_self_ };
            let mut address = 0_u64;
            while self.total < MOST {
                let mut size = 0_u64;
                let mut info = RegionInfo::default();
                let mut count = REGION_INFO_COUNT;
                let mut name: libc::mach_port_t = 0;
                // SAFETY: every pointer is to a live local of the size the call
                // expects; `count` says how many ints `info` holds.
                let found = unsafe {
                    mach_vm_region(
                        task,
                        &raw mut address,
                        &raw mut size,
                        VM_REGION_BASIC_INFO_64,
                        (&raw mut info).cast(),
                        &raw mut count,
                        &raw mut name,
                    )
                };
                if found != 0 || size == 0 {
                    break;
                }
                let protection = info.protection;
                let shared = info.shared;
                if protection & VM_PROT_READ != 0 && shared == 0 && size <= BIGGEST_REGION {
                    self.hold_region(task, address, size);
                }
                let Some(next) = address.checked_add(size) else {
                    break;
                };
                address = next;
            }
            self.total
        }

        fn hold_region(&mut self, task: libc::mach_port_t, start: u64, size: u64) {
            let end = start + size;
            let mut at = start;
            let mut flags = vec![0_i32; PAGES_PER_QUERY as usize];
            while at < end && self.total < MOST {
                let span = (end - at).min(PAGES_PER_QUERY * self.page);
                let mut count = span / self.page;
                // SAFETY: `flags` has room for `count` ints, and lives through
                // the call.
                let asked = unsafe {
                    mach_vm_page_range_query(
                        task,
                        at,
                        span,
                        flags.as_mut_ptr() as u64,
                        &raw mut count,
                    )
                };
                if asked != 0 {
                    return;
                }
                let mut run: Option<u64> = None;
                for (i, &flag) in flags.iter().take(count as usize).enumerate() {
                    let page = at + i as u64 * self.page;
                    if flag & IN_USE != 0 && !self.locked.contains(&page) {
                        run.get_or_insert(page);
                    } else if let Some(from) = run.take() {
                        self.lock(from, page);
                    }
                }
                let after = at + count * self.page;
                if let Some(from) = run {
                    self.lock(from, after);
                }
                if count == 0 {
                    return;
                }
                at = after;
            }
        }

        fn lock(&mut self, from: u64, to: u64) {
            let len = (to - from).min(MOST.saturating_sub(self.total));
            if len == 0 {
                return;
            }
            // SAFETY: locking pages changes no memory. A range that went away
            // meanwhile only makes the call fail.
            let done = unsafe { libc::mlock(from as *const libc::c_void, len as usize) };
            if done == 0 {
                let mut page = from;
                while page < from + len {
                    self.locked.insert(page);
                    page += self.page;
                }
                self.total += len;
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn memory_in_use_is_locked_once() {
            let mut holder = Holder::new();
            let first = holder.look();
            assert!(first > 0, "nothing was locked");
            assert!(first <= MOST);
            let pages = holder.locked.len();
            // A second look locks only what is new, not everything again.
            let again = holder.look();
            assert!(again >= first);
            assert!(holder.locked.len() >= pages);
            assert_eq!(holder.locked.len() as u64 * holder.page, again);
        }
    }
}

#[cfg(windows)]
use win as imp;

#[cfg(windows)]
mod win {
    use windows::Win32::System::Memory::{
        QUOTA_LIMITS_HARDWS_MAX_DISABLE, QUOTA_LIMITS_HARDWS_MIN_ENABLE, SetProcessWorkingSetSizeEx,
    };
    use windows::Win32::System::Threading::{
        ABOVE_NORMAL_PRIORITY_CLASS, GetCurrentProcess, SetPriorityClass,
    };

    /// Memory Windows keeps for DeskMesh whatever else needs it. More than
    /// DeskMesh uses, so none of it is ever trimmed.
    const KEPT: usize = 128 * 1024 * 1024;
    /// Only a soft limit; DeskMesh can grow past it.
    const USUAL_MOST: usize = 512 * 1024 * 1024;

    pub(super) fn keep_in_memory() {
        // SAFETY: plain requests about this process, through a handle that
        // needs no closing.
        let (kept, raised) = unsafe {
            let me = GetCurrentProcess();
            let kept = SetProcessWorkingSetSizeEx(
                me,
                KEPT,
                USUAL_MOST,
                QUOTA_LIMITS_HARDWS_MIN_ENABLE | QUOTA_LIMITS_HARDWS_MAX_DISABLE,
            );
            let raised = SetPriorityClass(me, ABOVE_NORMAL_PRIORITY_CLASS);
            (kept, raised)
        };
        crate::note(match kept {
            Ok(()) => format!("{} MB of memory kept in RAM", KEPT / (1024 * 1024)),
            Err(e) => format!("memory could not be kept in RAM: {e}"),
        });
        if let Err(e) = raised {
            crate::note(format_args!("priority could not be raised: {e}"));
        }
    }
}

#[cfg(target_os = "linux")]
use linux as imp;

#[cfg(target_os = "linux")]
mod linux {
    pub(super) fn keep_in_memory() {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limit` is a live local of the right type.
        let known = unsafe { libc::getrlimit(libc::RLIMIT_MEMLOCK, &raw mut limit) } == 0;
        if !known || limit.rlim_max != libc::RLIM_INFINITY {
            crate::note("memory not held in RAM: this system allows only a little locked memory");
            return;
        }
        limit.rlim_cur = libc::RLIM_INFINITY;
        // SAFETY: as above; raising the soft limit up to the hard one is allowed.
        unsafe { libc::setrlimit(libc::RLIMIT_MEMLOCK, &raw const limit) };
        // Pages are locked as they are first used, so reserved but unused
        // memory, such as most of each thread's stack, costs nothing.
        let flags = libc::MCL_CURRENT | libc::MCL_FUTURE;
        // SAFETY: plain requests about this process.
        let done =
            unsafe { libc::mlockall(flags | libc::MCL_ONFAULT) == 0 || libc::mlockall(flags) == 0 };
        crate::note(if done {
            "memory held in RAM"
        } else {
            "memory could not be held in RAM"
        });
    }
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
mod imp {
    pub(super) fn keep_in_memory() {}
}
