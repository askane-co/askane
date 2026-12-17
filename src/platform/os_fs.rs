use std::fs::OpenOptions;
use std::path::{Path, PathBuf};

pub fn open_options_no_reparse(opts: &mut OpenOptions) {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "x86")
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0x20000;
        opts.custom_flags(O_NOFOLLOW);
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0x8000;
        opts.custom_flags(O_NOFOLLOW);
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0x0100;
        opts.custom_flags(O_NOFOLLOW);
    }
    #[cfg(not(any(
        windows,
        all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")
        ),
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    let _ = opts;
}

#[cfg(windows)]
mod win_fs {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};

    pub type Handle = *mut c_void;
    const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;
    const FILE_SHARE_ALL: u32 = 0x0000_0007;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            lpFileName: *const u16,
            dwDesiredAccess: u32,
            dwShareMode: u32,
            lpSecurityAttributes: *const c_void,
            dwCreationDisposition: u32,
            dwFlagsAndAttributes: u32,
            hTemplateFile: Handle,
        ) -> Handle;
        fn CloseHandle(hObject: Handle) -> i32;
        fn GetFileInformationByHandle(
            hFile: Handle,
            lpFileInformation: *mut ByHandleFileInformation,
        ) -> i32;
        fn GetFinalPathNameByHandleW(
            hFile: Handle,
            lpszFilePath: *mut u16,
            cchFilePath: u32,
            dwFlags: u32,
        ) -> u32;
    }

    fn handle_final_path(handle: Handle) -> Result<PathBuf, String> {
        let mut buf = vec![0u16; 512];
        let mut len = unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, 0) };
        if len == 0 {
            return Err("GetFinalPathNameByHandleW failed".to_string());
        }
        if (len as usize) >= buf.len() {
            if len > 32768 {
                return Err("Final file path exceeds safety limit".to_string());
            }
            buf.resize(len as usize + 1, 0);
            len = unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, 0) };
            if len == 0 || (len as usize) >= buf.len() {
                return Err("GetFinalPathNameByHandleW failed".to_string());
            }
        }
        Ok(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
    }

    pub fn final_path_of_file(file: &std::fs::File) -> Result<PathBuf, String> {
        handle_final_path(file.as_raw_handle() as Handle)
    }

    pub fn verify_directory_no_reparse(dir: &Path) -> Result<PathBuf, String> {
        let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                0,
                FILE_SHARE_ALL,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(format!("Failed to open directory handle '{}'", dir.display()));
        }
        let mut info = ByHandleFileInformation::default();
        let info_ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
        if info_ok == 0 {
            unsafe {
                CloseHandle(handle);
            }
            return Err(format!("Failed to inspect directory '{}'", dir.display()));
        }
        let is_reparse = (info.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
        let is_dir = (info.file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0;
        if is_reparse || !is_dir {
            unsafe {
                CloseHandle(handle);
            }
            return Err(format!(
                "Refusing to traverse symlink/reparse directory '{}'",
                dir.display()
            ));
        }
        let final_res = handle_final_path(handle);
        unsafe {
            CloseHandle(handle);
        }
        final_res
    }
}

#[cfg(not(windows))]
mod unix_fs {
    use std::fs::OpenOptions;
    use std::path::{Path, PathBuf};

    #[cfg(target_os = "macos")]
    unsafe extern "C" {
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    }

    pub fn final_path_of_file(file: &std::fs::File) -> Result<PathBuf, String> {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::io::AsRawFd;
            let fd_link = format!("/proc/self/fd/{}", file.as_raw_fd());
            if let Ok(target) = std::fs::read_link(&fd_link) {
                return Ok(target);
            }
        }
        #[cfg(target_os = "macos")]
        {
            use std::ffi::CStr;
            use std::os::unix::io::AsRawFd;
            const F_GETPATH: i32 = 50;
            let mut buf = [0u8; 4096];
            if unsafe { fcntl(file.as_raw_fd(), F_GETPATH, buf.as_mut_ptr()) } != -1 {
                if let Ok(cstr) = CStr::from_bytes_until_nul(&buf) {
                    if let Ok(s) = cstr.to_str() {
                        return Ok(PathBuf::from(s));
                    }
                }
            }
        }
        let _ = file;
        Err("Unable to determine final handle path on this OS".to_string())
    }

    pub fn verify_directory_no_reparse(dir: &Path) -> Result<PathBuf, String> {
        let mut opts = OpenOptions::new();
        opts.read(true);
        super::open_options_no_reparse(&mut opts);
        let file = opts
            .open(dir)
            .map_err(|e| format!("Failed to open directory '{}': {}", dir.display(), e))?;
        let meta = file
            .metadata()
            .map_err(|e| format!("Failed to inspect directory '{}': {}", dir.display(), e))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "Refusing to traverse non-directory or symlink '{}'",
                dir.display()
            ));
        }
        final_path_of_file(&file).or_else(|_| std::fs::canonicalize(dir).map_err(|e| e.to_string()))
    }
}

pub fn final_path_of_file(file: &std::fs::File) -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        win_fs::final_path_of_file(file)
    }
    #[cfg(not(windows))]
    {
        unix_fs::final_path_of_file(file)
    }
}

pub fn verify_directory_no_reparse(dir: &Path) -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        win_fs::verify_directory_no_reparse(dir)
    }
    #[cfg(not(windows))]
    {
        unix_fs::verify_directory_no_reparse(dir)
    }
}
