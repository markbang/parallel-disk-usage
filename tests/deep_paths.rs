#![cfg(target_os = "linux")]
#![cfg(feature = "cli")]

pub mod _utils;
pub use _utils::*;

use command_extra::CommandExtra;
use std::{
    ffi::CString,
    fs,
    io::Write,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{ffi::OsStrExt, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const LEVELS: usize = 25;

struct DeepFixture {
    base: PathBuf,
    deep_leaf_dir: PathBuf,
}

impl DeepFixture {
    fn create(tag: &str, segment_len: usize) -> Self {
        let base = std::env::temp_dir().join(format!(
            "pdu-deep-{tag}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let deep_root = base.join("deep");
        let shallow_root = base.join("shallow");
        fs::create_dir_all(&deep_root).expect("create deep root");
        fs::create_dir_all(&shallow_root).expect("create shallow root");

        let root_c = CString::new(deep_root.as_os_str().as_bytes()).expect("cstring");
        let mut dir_fd = unsafe {
            let fd = libc::open(
                root_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            );
            assert!(fd >= 0, "open deep root");
            OwnedFd::from_raw_fd(fd)
        };

        let mut deep_leaf_dir = deep_root;
        for level in 0..LEVELS {
            let name = format!("{level:02}{}", "z".repeat(segment_len));
            deep_leaf_dir.push(&name);
            let cname = CString::new(name.as_str()).expect("segment cstring");
            unsafe {
                assert_eq!(libc::mkdirat(dir_fd.as_raw_fd(), cname.as_ptr(), 0o755), 0);
                let next = libc::openat(
                    dir_fd.as_raw_fd(),
                    cname.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                );
                assert!(next >= 0, "openat segment");
                dir_fd = OwnedFd::from_raw_fd(next);
            }
        }

        // Regular file hardlinked into the shallow sibling branch.
        let tail_c = CString::new("tail").unwrap();
        let shallow_tail_c =
            CString::new(shallow_root.join("tail").as_os_str().as_bytes()).unwrap();
        unsafe {
            let fd = libc::openat(
                dir_fd.as_raw_fd(),
                tail_c.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
                0o600,
            );
            assert!(fd >= 0, "create tail");
            let mut file = fs::File::from_raw_fd(fd);
            file.write_all(&[b'x'; 8192]).expect("write tail");
            drop(file);

            assert_eq!(
                libc::linkat(
                    dir_fd.as_raw_fd(),
                    tail_c.as_ptr(),
                    libc::AT_FDCWD,
                    shallow_tail_c.as_ptr(),
                    0,
                ),
                0,
                "hardlink deep tail to shallow tail",
            );

            // Unreadable mode-000 regular file and dangling symlink at depth > PATH_MAX.
            let locked_c = CString::new("locked").unwrap();
            let lfd = libc::openat(
                dir_fd.as_raw_fd(),
                locked_c.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
                0o600,
            );
            assert!(lfd >= 0, "create locked");
            let mut lfile = fs::File::from_raw_fd(lfd);
            lfile.write_all(&[b'y'; 4096]).expect("write locked");
            drop(lfile);
            assert_eq!(
                libc::fchmodat(dir_fd.as_raw_fd(), locked_c.as_ptr(), 0, 0),
                0
            );

            let dangle_target = CString::new("missing-target").unwrap();
            let dangle_name = CString::new("dangling").unwrap();
            assert_eq!(
                libc::symlinkat(
                    dangle_target.as_ptr(),
                    dir_fd.as_raw_fd(),
                    dangle_name.as_ptr()
                ),
                0,
            );
        }

        DeepFixture {
            base,
            deep_leaf_dir,
        }
    }
}

impl Drop for DeepFixture {
    fn drop(&mut self) {
        let root_c = CString::new(self.base.as_os_str().as_bytes()).unwrap();
        unsafe fn wipe_at(dir_fd: i32) {
            unsafe {
                let dup = libc::fcntl(dir_fd, libc::F_DUPFD_CLOEXEC, 0);
                if dup < 0 {
                    return;
                }
                let dirp = libc::fdopendir(dup);
                if dirp.is_null() {
                    libc::close(dup);
                    return;
                }
                loop {
                    let entry = libc::readdir(dirp);
                    if entry.is_null() {
                        break;
                    }
                    let name = std::ffi::CStr::from_ptr((*entry).d_name.as_ptr());
                    let bytes = name.to_bytes();
                    if bytes == b"." || bytes == b".." {
                        continue;
                    }
                    let mut st = std::mem::zeroed();
                    if libc::fstatat(dir_fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) == 0
                        && (st.st_mode & libc::S_IFMT) == libc::S_IFDIR
                    {
                        libc::fchmodat(dir_fd, name.as_ptr(), 0o700, 0);
                        let sub = libc::openat(
                            dir_fd,
                            name.as_ptr(),
                            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                        );
                        if sub >= 0 {
                            wipe_at(sub);
                            libc::close(sub);
                        }
                        libc::unlinkat(dir_fd, name.as_ptr(), libc::AT_REMOVEDIR);
                    } else {
                        libc::unlinkat(dir_fd, name.as_ptr(), 0);
                    }
                }
                libc::closedir(dirp);
            }
        }
        unsafe {
            let fd = libc::open(
                root_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            );
            if fd >= 0 {
                wipe_at(fd);
                libc::close(fd);
            }
        }
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn run_pdu(target: &Path, quantity: &str, extra: &[&str], nofile: Option<u64>) -> u64 {
    let mut cmd = Command::new(PDU)
        .with_arg(format!("--quantity={quantity}"))
        .with_arg("--deduplicate-hardlinks")
        .with_arg("--one-file-system")
        .with_arg("--json-output")
        .with_args(extra)
        .with_arg("--")
        .with_arg(target)
        .with_stdin(Stdio::null())
        .with_stdout(Stdio::piped())
        .with_stderr(Stdio::piped());
    if let Some(limit) = nofile {
        unsafe {
            cmd.pre_exec(move || {
                let rlim = libc::rlimit {
                    rlim_cur: limit,
                    rlim_max: limit,
                };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &rlim) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let output = cmd.output().expect("spawn pdu");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stderr.trim().is_empty(),
        "pdu failed (status={:?}): {stderr}",
        output.status,
    );
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("parse JSON output");
    value["tree"]["size"].as_u64().expect("tree.size")
}

fn run_gnu_du_blocks(target: &Path) -> u64 {
    let output = Command::new("du")
        .with_arg("-sB1")
        .with_arg("--")
        .with_arg(target)
        .output()
        .expect("spawn du");
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "du failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .expect("du size")
        .parse()
        .expect("parse du size")
}

#[test]
fn paths_exceeding_path_max_match_gnu_du_and_stay_within_low_nofile() {
    let deep = DeepFixture::create("exceed", 195);
    assert!(
        deep.deep_leaf_dir.as_os_str().len() > libc::PATH_MAX as usize + 500,
        "expected path > PATH_MAX, got {}",
        deep.deep_leaf_dir.as_os_str().len(),
    );

    let cohub_flags = [
        "--threads=8",
        "--max-depth=1",
        "--no-sort",
        "--omit-json-shared-details",
        "--omit-json-shared-summary",
    ];

    let expected_blocks = run_gnu_du_blocks(&deep.base);
    for quantity in ["apparent-size", "block-size"] {
        let root_only = run_pdu(&deep.base, quantity, &cohub_flags, None);
        let full_aware = run_pdu(
            &deep.base,
            quantity,
            &["--threads=8", "--max-depth=10"],
            None,
        );
        assert_eq!(root_only, full_aware, "{quantity}: root-only vs full-aware");
        if quantity == "block-size" {
            assert_eq!(root_only, expected_blocks, "block-size: pdu vs GNU du -sB1");
        }

        let capped = run_pdu(&deep.base, quantity, &cohub_flags, Some(64));
        assert_eq!(capped, root_only, "{quantity}: under RLIMIT_NOFILE=64");
    }

    // Passing a > PATH_MAX path directly as the CLI root argument also succeeds
    // (even GNU `du` fails with `ENAMETOOLONG` on a > PATH_MAX CLI root argument).
    let leaf_apparent = run_pdu(&deep.deep_leaf_dir, "apparent-size", &cohub_flags, None);
    let shallow = DeepFixture::create("shallow", 4);
    let expected_leaf_apparent =
        run_pdu(&shallow.deep_leaf_dir, "apparent-size", &cohub_flags, None);
    assert_eq!(
        leaf_apparent, expected_leaf_apparent,
        "deep CLI root argument vs shallow leaf dir"
    );
}
