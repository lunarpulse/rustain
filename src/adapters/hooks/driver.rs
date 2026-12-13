//! The trusted golden-test driver (Story 23.2a, AC4, AC6): `rustain __hook-driver price-jq
//! <jq>`.
//!
//! The operator registers this very rustain executable as the check's command with
//! `result_protocol = "driver-v1"` (the registry refuses the mode for any other
//! program). The driver owns the assertion: it runs the fixed, trusted `jq` on the
//! workspace's `price.jq` filter over the fixed input `{"price":3,"qty":2}`, requires one
//! complete bounded JSON number and compares it with the expected value `6` *in this code*.
//! Neither the program, its arguments, the input nor the oracle come from the project; the
//! workspace's filter is only the value under test. Only after that assertion does it write
//! one byte to the private verdict pipe it was given as descriptor 3: `P` and exit 0, or `F`
//! and exit 1. Tool failure, a missing or invalid result or excess output is a failure to
//! reach a verdict (exit 2, nothing written), never `F`.
//!
//! The verdict descriptor is marked close-on-exec before anything else, so neither `jq` nor
//! any process it starts can hold, inherit or write it; no workspace code runs inside this
//! process.

use std::io::{Read as _, Write as _};
use std::os::fd::{FromRawFd as _, RawFd};
use std::process::{Command, Stdio};

use super::registry::{DRIVER_ARG0, DRIVER_TEST_PRICE_JQ};

/// The descriptor the runner places the verdict writer on.
const VERDICT_FD: RawFd = 3;
const INPUT: &[u8] = br#"{"price":3,"qty":2}"#;
const EXPECTED: f64 = 6.0;
const FILTER_FILE: &str = "price.jq";
const MAX_RESULT_BYTES: u64 = 64;

/// Dispatch only the exact private argv shape, before any runtime initialization.
pub fn is_driver_invocation() -> bool {
    let mut args = std::env::args_os();
    args.next();
    args.next().as_deref() == Some(std::ffi::OsStr::new(DRIVER_ARG0))
}

/// Run the driver; the return value is the process exit status.
pub fn run_driver() -> i32 {
    // First: nothing started below may inherit the verdict writer.
    // SAFETY: setting FD_CLOEXEC on a descriptor number; an invalid one just fails.
    if unsafe { libc::fcntl(VERDICT_FD, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
        eprintln!("hook-driver: no verdict channel");
        return 2;
    }
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let jq = match args.as_slice() {
        [name, test, jq]
            if name == DRIVER_ARG0 && test == DRIVER_TEST_PRICE_JQ && !jq.is_empty() =>
        {
            jq
        }
        _ => {
            eprintln!("hook-driver: unsupported invocation");
            return 2;
        }
    };
    match price_jq(jq) {
        Ok(Verdict::Pass) => finish(b'P', 0, "price-jq: the transform produced the expected 6"),
        Ok(Verdict::Fail(actual)) => finish(
            b'F',
            1,
            &format!("price-jq: the transform produced {actual}; the expected result is 6"),
        ),
        Err(reason) => {
            eprintln!("hook-driver: {reason}");
            2
        }
    }
}

enum Verdict {
    Pass,
    Fail(String),
}

fn price_jq(jq: &std::ffi::OsStr) -> Result<Verdict, String> {
    let mut child = Command::new(jq)
        .args(["-c", "-f", FILTER_FILE])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("the trusted jq could not be started: {e}"))?;
    {
        let mut stdin = child.stdin.take().ok_or("jq stdin unavailable")?;
        stdin
            .write_all(INPUT)
            .map_err(|e| format!("could not give jq its input: {e}"))?;
    }
    let mut stdout = child.stdout.take().ok_or("jq stdout unavailable")?;
    let mut out = Vec::new();
    (&mut stdout)
        .take(MAX_RESULT_BYTES + 1)
        .read_to_end(&mut out)
        .map_err(|e| format!("could not read jq's result: {e}"))?;
    let overflow = out.len() as u64 > MAX_RESULT_BYTES;
    if overflow {
        let _ = child.kill();
    }
    let status = child
        .wait()
        .map_err(|e| format!("could not wait for jq: {e}"))?;
    if overflow {
        return Err("jq produced more output than one number".into());
    }
    if !status.success() {
        return Err(format!("jq failed ({status})"));
    }
    let text = std::str::from_utf8(&out).map_err(|_| "jq's result is not text".to_string())?;
    // One complete JSON number: exactly one value, followed by at most a newline.
    let value: serde_json::Value = serde_json::from_str(text.trim_end_matches('\n'))
        .map_err(|_| "jq's result is not one JSON value".to_string())?;
    let serde_json::Value::Number(number) = value else {
        return Err("jq's result is not a JSON number".into());
    };
    let actual = number
        .as_f64()
        .ok_or_else(|| "jq's result is not representable".to_string())?;
    if (actual - EXPECTED).abs() < f64::EPSILON {
        Ok(Verdict::Pass)
    } else {
        Ok(Verdict::Fail(number.to_string()))
    }
}

/// Emit the one-byte record, then report on stdout and exit.
fn finish(record: u8, code: i32, message: &str) -> i32 {
    // SAFETY: descriptor 3 is the private verdict writer handed to this process; it is
    // owned here and closed when `file` drops, which is the EOF the runner waits for.
    let mut file = unsafe { std::fs::File::from_raw_fd(VERDICT_FD) };
    if file.write_all(&[record]).is_err() {
        eprintln!("hook-driver: the verdict could not be written");
        return 2;
    }
    drop(file);
    println!("{message}");
    code
}
