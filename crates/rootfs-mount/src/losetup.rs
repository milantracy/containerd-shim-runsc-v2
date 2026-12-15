// Copyright 2026 The gVisor Authors.
// Copyright The containerd Authors.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Loop device setup, ported from `core/mount/losetup_linux.go`.

use std::hash::{BuildHasher, Hasher};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::OnceLock;
use std::time::Duration;

use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;

use crate::error::{Error, errno_string};

const LOOP_CONTROL_PATH: &str = "/dev/loop-control";
const EBUSY_STRING: &str = "device or resource busy";

// linux/loop.h
const LOOP_SET_FD: u32 = 0x4C00;
const LOOP_CLR_FD: u32 = 0x4C01;
const LOOP_SET_STATUS64: u32 = 0x4C04;
const LOOP_SET_DIRECT_IO: u32 = 0x4C08;
const LOOP_CONFIGURE: u32 = 0x4C0A;
const LOOP_CTL_GET_FREE: u32 = 0x4C82;
const LO_FLAGS_READ_ONLY: u32 = 1;
const LO_FLAGS_AUTOCLEAR: u32 = 4;
const LO_FLAGS_DIRECT_IO: u32 = 16;
const LO_NAME_SIZE: usize = 64;
const LO_KEY_SIZE: usize = 32;

/// `struct loop_info64`.
#[repr(C)]
#[derive(Clone, Copy)]
struct LoopInfo64 {
    lo_device: u64,
    lo_inode: u64,
    lo_rdevice: u64,
    lo_offset: u64,
    lo_sizelimit: u64,
    lo_number: u32,
    lo_encrypt_type: u32,
    lo_encrypt_key_size: u32,
    lo_flags: u32,
    lo_file_name: [u8; LO_NAME_SIZE],
    lo_crypt_name: [u8; LO_NAME_SIZE],
    lo_encrypt_key: [u8; LO_KEY_SIZE],
    lo_init: [u64; 2],
}

/// `struct loop_config`.
#[repr(C)]
#[derive(Clone, Copy)]
struct LoopConfig {
    fd: u32,
    block_size: u32,
    info: LoopInfo64,
    reserved: [u64; 8],
}

const _: () = assert!(std::mem::size_of::<LoopInfo64>() == 232);
const _: () = assert!(std::mem::size_of::<LoopConfig>() == 304);

impl LoopInfo64 {
    fn zeroed() -> Self {
        LoopInfo64 {
            lo_device: 0,
            lo_inode: 0,
            lo_rdevice: 0,
            lo_offset: 0,
            lo_sizelimit: 0,
            lo_number: 0,
            lo_encrypt_type: 0,
            lo_encrypt_key_size: 0,
            lo_flags: 0,
            lo_file_name: [0; LO_NAME_SIZE],
            lo_crypt_name: [0; LO_NAME_SIZE],
            lo_encrypt_key: [0; LO_KEY_SIZE],
            lo_init: [0; 2],
        }
    }

    /// Go `copy(info.File_name[:], backingFile)`: truncates, no forced NUL.
    fn set_file_name(&mut self, name: &[u8]) {
        for (d, s) in self.lo_file_name.iter_mut().zip(name) {
            *d = *s;
        }
    }
}

/// Go `LoopParams`.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct LoopParams {
    pub readonly: bool,
    pub autoclear: bool,
    pub direct: bool,
}

/// An attached loop device; the fd keeps `LO_FLAGS_AUTOCLEAR` from firing
/// until it is dropped (after the mount).
pub(crate) struct LoopDevice {
    pub name: String,
    _fd: OwnedFd,
}

fn last_errno() -> Errno {
    Errno::from_io_error(&std::io::Error::last_os_error()).unwrap_or(Errno::IO)
}

/// `ioctl(fd, req, arg)` with an integer argument (Go `IoctlSetInt` /
/// `IoctlRetInt`); returns the non-negative result.
fn ioctl_int(fd: &OwnedFd, req: u32, arg: libc::c_ulong) -> Result<libc::c_int, Errno> {
    // SAFETY: `fd` is a valid open fd for the duration of the call, and the
    // loop ioctls used with this helper (LOOP_CTL_GET_FREE, LOOP_SET_FD,
    // LOOP_CLR_FD, LOOP_SET_DIRECT_IO) take an integer argument by value,
    // so the kernel does not dereference `arg`.
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), req as _, arg) };
    if r < 0 { Err(last_errno()) } else { Ok(r) }
}

/// `ioctl(fd, req, &mut T)`.
fn ioctl_ptr<T>(fd: &OwnedFd, req: u32, arg: &mut T) -> Result<(), Errno> {
    // SAFETY: `fd` is a valid open fd; `arg` is an exclusive reference to a
    // live, properly sized `#[repr(C)]` struct matching the layout the
    // kernel expects for `req` (checked by the size asserts above), valid
    // for the whole call.
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), req as _, arg as *mut T) };
    if r < 0 { Err(last_errno()) } else { Ok(()) }
}

fn open(path: &str, flags: OFlags) -> Result<OwnedFd, Errno> {
    rustix::fs::open(path, flags | OFlags::CLOEXEC, Mode::empty())
}

fn get_free_loop_dev() -> Result<u32, Error> {
    let ctrl = open(LOOP_CONTROL_PATH, OFlags::RDWR).map_err(|e| {
        // Go wraps with %v, so the errno is not in the chain.
        Error::msg(format!(
            "could not open {LOOP_CONTROL_PATH}: open {LOOP_CONTROL_PATH}: {}",
            errno_string(e)
        ))
    })?;
    let num = ioctl_int(&ctrl, LOOP_CTL_GET_FREE, 0)
        .map_err(|e| Error::wrap("could not get free loop device", Error::from_errno(e)))?;
    Ok(num as u32)
}

/// Go `kernel.GreaterEqualThan(5.8)`: `None` when the release does not
/// parse as `%d.%d`.
fn kernel_at_least_5_8() -> Option<bool> {
    static V: OnceLock<Option<(i64, i64)>> = OnceLock::new();
    let v = *V.get_or_init(|| {
        let uts = rustix::system::uname();
        parse_release(uts.release().to_bytes())
    });
    let (k, m) = v?;
    Some(k > 5 || (k == 5 && m >= 8))
}

/// Go `fmt.Sscanf(release, "%d.%d", ...)` (leading spaces and a sign are
/// accepted, trailing text ignored).
fn parse_release(s: &[u8]) -> Option<(i64, i64)> {
    fn int(s: &[u8]) -> Option<(i64, &[u8])> {
        let s = s.trim_ascii_start();
        let (neg, s) = match s.first() {
            Some(b'-') => (true, s.get(1..)?),
            Some(b'+') => (false, s.get(1..)?),
            _ => (false, s),
        };
        let n = s.iter().take_while(|b| b.is_ascii_digit()).count();
        if n == 0 {
            return None;
        }
        let v: i64 = std::str::from_utf8(s.get(..n)?).ok()?.parse().ok()?;
        Some((if neg { -v } else { v }, s.get(n..)?))
    }
    let (k, rest) = int(s)?;
    let rest = rest.strip_prefix(b".")?;
    let (m, _) = int(rest)?;
    Some((k, m))
}

fn setup_loop_dev(backing: &str, loop_dev: &str, param: LoopParams) -> Result<OwnedFd, Error> {
    let flags = if param.readonly {
        OFlags::RDONLY
    } else {
        OFlags::RDWR
    };
    let back = open(backing, flags).map_err(|e| {
        Error::wrap(
            format!("could not open backing file: {backing}"),
            Error::path_error("open", backing.as_bytes(), e),
        )
    })?;
    let lo = open(loop_dev, flags).map_err(|e| {
        Error::wrap(
            format!("could not open loop device: {loop_dev}"),
            Error::path_error("open", loop_dev.as_bytes(), e),
        )
    })?;

    if kernel_at_least_5_8() == Some(true) {
        let mut info = LoopInfo64::zeroed();
        info.set_file_name(backing.as_bytes());
        if param.readonly {
            info.lo_flags |= LO_FLAGS_READ_ONLY;
        }
        if param.autoclear {
            info.lo_flags |= LO_FLAGS_AUTOCLEAR;
        }
        if param.direct {
            info.lo_flags |= LO_FLAGS_DIRECT_IO;
        }
        let mut config = LoopConfig {
            fd: back.as_raw_fd() as u32,
            block_size: 0,
            info,
            reserved: [0; 8],
        };
        ioctl_ptr(&lo, LOOP_CONFIGURE, &mut config).map_err(|e| {
            Error::wrap(
                format!("failed to configure loop device: {loop_dev}"),
                Error::from_errno(e),
            )
        })?;
        return Ok(lo);
    }

    ioctl_int(&lo, LOOP_SET_FD, back.as_raw_fd() as libc::c_ulong).map_err(|e| {
        Error::wrap(
            format!("could not set loop fd for device: {loop_dev}"),
            Error::from_errno(e),
        )
    })?;
    let clear = |lo: &OwnedFd| {
        let _ = ioctl_int(lo, LOOP_CLR_FD, 0);
    };

    let mut info = LoopInfo64::zeroed();
    info.set_file_name(backing.as_bytes());
    if param.readonly {
        info.lo_flags |= LO_FLAGS_READ_ONLY;
    }
    if param.autoclear {
        info.lo_flags |= LO_FLAGS_AUTOCLEAR;
    }
    if let Err(e) = ioctl_ptr(&lo, LOOP_SET_STATUS64, &mut info) {
        clear(&lo);
        return Err(Error::wrap(
            "failed to set loop device info",
            Error::from_errno(e),
        ));
    }
    if param.direct
        && let Err(e) = ioctl_int(&lo, LOOP_SET_DIRECT_IO, 1)
    {
        clear(&lo);
        return Err(Error::wrap(
            "failed to setup loop with direct",
            Error::from_errno(e),
        ));
    }
    Ok(lo)
}

/// A random number in `[0, n)` (Go `randutil.Intn`), for retry backoff.
fn rand_below(n: u64) -> u64 {
    if n == 0 {
        return 0;
    }
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(n);
    h.finish() % n
}

/// Go `setupLoop`.
pub(crate) fn setup_loop(backing: &str, param: LoopParams) -> Result<LoopDevice, Error> {
    for retry in 1u64..100 {
        let num = get_free_loop_dev()?;
        let name = format!("/dev/loop{num}");
        match setup_loop_dev(backing, &name, param) {
            Ok(fd) => return Ok(LoopDevice { name, _fd: fd }),
            Err(e) => {
                if e.to_string().contains(EBUSY_STRING) {
                    std::thread::sleep(Duration::from_millis(rand_below(retry * 10)));
                    continue;
                }
                return Err(e);
            }
        }
    }
    Err(Error::msg("timeout creating new loopback device"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_parse() {
        assert_eq!(parse_release(b"5.8.0-generic"), Some((5, 8)));
        assert_eq!(parse_release(b"3.12-1-amd64"), Some((3, 12)));
        assert_eq!(parse_release(b"7.0.0-44-generic"), Some((7, 0)));
        assert_eq!(parse_release(b"x.1"), None);
        assert_eq!(parse_release(b"5"), None);
        assert_eq!(parse_release(b""), None);
    }

    #[test]
    fn file_name_truncates() {
        let mut i = LoopInfo64::zeroed();
        i.set_file_name(&[b'a'; 100]);
        assert!(i.lo_file_name.iter().all(|&b| b == b'a'));
    }

    #[test]
    fn rand_bounds() {
        for n in 1..50 {
            assert!(rand_below(n) < n);
        }
        assert_eq!(rand_below(0), 0);
    }
}
