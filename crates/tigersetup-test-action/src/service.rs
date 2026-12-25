//! `--service`: this program as a Windows service, for the lab rows about
//! packages that install one. What it does as it starts, stops and fails is
//! chosen by its arguments, and every step is a line in its log, so a row
//! reads what the Service Control Manager really did to it.

use std::io::Write;
use std::path::PathBuf;
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::time::Duration;

use windows_sys::Win32::Foundation::NO_ERROR;
use windows_sys::Win32::System::Services::*;

/// How often a pending state reports progress, and how long after a report
/// the service says it needs for the next.
const STEP: Duration = Duration::from_millis(500);
const WAIT_HINT_MS: u32 = 2000;
/// The service-specific exit code of `--fail-start`.
const FAIL_START_CODE: u32 = 42;

struct Options {
    name: String,
    log: Option<PathBuf>,
    start_seconds: u64,
    stop_seconds: u64,
    fail_start: bool,
    crash_after: Option<u64>,
}

static OPTIONS: OnceLock<Options> = OnceLock::new();
static STATUS: AtomicIsize = AtomicIsize::new(0);
static CHECKPOINT: AtomicU32 = AtomicU32::new(0);
static STOPPING: AtomicBool = AtomicBool::new(false);

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn log(what: &str) {
    let Some(path) = OPTIONS.get().and_then(|options| options.log.as_ref()) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
    {
        let _ = file.write_all(format!("{seconds} {what}\r\n").as_bytes());
        // A row reads the log after a power cut.
        let _ = file.sync_all();
    }
}

fn report(state: u32, specific_exit_code: u32) {
    const ERROR_SERVICE_SPECIFIC_ERROR: u32 = 1066;
    let pending = matches!(state, SERVICE_START_PENDING | SERVICE_STOP_PENDING);
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        },
        dwWin32ExitCode: if specific_exit_code == 0 {
            NO_ERROR
        } else {
            ERROR_SERVICE_SPECIFIC_ERROR
        },
        dwServiceSpecificExitCode: specific_exit_code,
        dwCheckPoint: if pending {
            CHECKPOINT.fetch_add(1, Ordering::Relaxed) + 1
        } else {
            0
        },
        dwWaitHint: if pending { WAIT_HINT_MS } else { 0 },
    };
    // SAFETY: the handle the manager gave this service, and a status.
    unsafe { SetServiceStatus(STATUS.load(Ordering::Relaxed) as _, &status) };
}

/// A pending state that takes its time and says so.
fn take(state: u32, seconds: u64) {
    report(state, 0);
    let steps = seconds * 1000 / STEP.as_millis() as u64;
    for _ in 0..steps {
        std::thread::sleep(STEP);
        report(state, 0);
    }
}

unsafe extern "system" fn control(
    control: u32,
    _event: u32,
    _data: *mut core::ffi::c_void,
    _context: *mut core::ffi::c_void,
) -> u32 {
    if matches!(control, SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN) {
        report(SERVICE_STOP_PENDING, 0);
        STOPPING.store(true, Ordering::Relaxed);
    }
    NO_ERROR
}

unsafe extern "system" fn service_main(_count: u32, _arguments: *mut *mut u16) {
    let Some(options) = OPTIONS.get() else { return };
    // SAFETY: a NUL-terminated name and a handler that lives for ever.
    let handle = unsafe {
        RegisterServiceCtrlHandlerExW(wide(&options.name).as_ptr(), Some(control), ptr::null())
    };
    STATUS.store(handle as isize, Ordering::Relaxed);
    log(&format!("starting pid={}", std::process::id()));
    take(SERVICE_START_PENDING, options.start_seconds);
    if options.fail_start {
        log("failing");
        report(SERVICE_STOPPED, FAIL_START_CODE);
        return;
    }
    if options.crash_after == Some(0) {
        log("crashing");
        std::process::abort();
    }
    report(SERVICE_RUNNING, 0);
    log("running");
    let started = std::time::Instant::now();
    while !STOPPING.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(100));
        if options
            .crash_after
            .is_some_and(|seconds| started.elapsed().as_secs() >= seconds)
        {
            log("crashing");
            std::process::abort();
        }
    }
    log("stopping");
    take(SERVICE_STOP_PENDING, options.stop_seconds);
    log("stopped");
    report(SERVICE_STOPPED, 0);
}

/// Runs as the service `arguments` describe:
/// `<name> [--log <path>] [--start-seconds <n>] [--stop-seconds <n>]
/// [--fail-start] [--crash-after <n>]`. Returns the process's exit code.
pub fn run(arguments: &[String]) -> i32 {
    let mut arguments = arguments.iter();
    let Some(name) = arguments.next() else {
        eprintln!("error: --service takes the service's name");
        return 2;
    };
    let mut options = Options {
        name: name.clone(),
        log: None,
        start_seconds: 0,
        stop_seconds: 0,
        fail_start: false,
        crash_after: None,
    };
    while let Some(argument) = arguments.next() {
        let mut number = || arguments.next().and_then(|text| text.parse::<u64>().ok());
        match argument.as_str() {
            "--log" => options.log = arguments.next().map(PathBuf::from),
            "--start-seconds" => options.start_seconds = number().unwrap_or(0),
            "--stop-seconds" => options.stop_seconds = number().unwrap_or(0),
            "--crash-after" => options.crash_after = number(),
            "--fail-start" => options.fail_start = true,
            other => {
                eprintln!("error: --service does not take {other:?}");
                return 2;
            }
        }
    }
    let name = wide(&options.name);
    let _ = OPTIONS.set(options);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_ptr().cast_mut(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: ptr::null_mut(),
            lpServiceProc: None,
        },
    ];
    // SAFETY: a table that ends with a null entry and outlives the call,
    // which returns when the service has stopped.
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        eprintln!(
            "error: not started by the Service Control Manager: {}",
            std::io::Error::last_os_error()
        );
        return 1;
    }
    0
}
