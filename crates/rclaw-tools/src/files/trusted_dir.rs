//! 受信目录句柄：附件副本的打开 / 创建 / 删除都从工作区根逐级下钻。
//!
//! 设计约束（设计稿 §17.4 / §18.4 / §19.3）：
//! - 不允许「先检查路径、再按路径打开」——两者之间目录可以被替换成符号链接或
//!   目录联接（Windows 重解析点），从而把读写带到工作区之外；
//! - 因此这里每一级都以**父目录句柄**为锚点打开下一级：
//!   - Unix/Android：`openat(2)` + `O_NOFOLLOW | O_DIRECTORY`；创建用
//!     `O_CREAT | O_EXCL | O_RDWR`（创建即可回读，R16-03），逐级建目录用
//!     `mkdirat`（已存在则打开并验证），删除用 `unlinkat(2)`；
//!   - Windows：`ntdll!NtCreateFile` 以 `RootDirectory` = 父句柄**相对解析**每个
//!     组件（没有公开的 Win32 等价物），并带 `FILE_OPEN_REPARSE_POINT` 打开组件
//!     本身，再用 `GetFileInformationByHandleEx(FileAttributeTagInfo)` 拒绝重解析
//!     点；末端创建/打开/删除同样全部相对句柄（A03/C3）。
//!
//! 安全边界说明：
//! - 相对句柄解析是内核行为：即便父目录在打开后被改名/替换，已持有的子句柄仍
//!   指向同一个真实目录；「先检查后打开」的窗口不复存在；
//! - 组件名在这里集中校验：拒绝 `.` / `..`、路径分隔符、`:`（NT 流分隔符）与
//!   控制字符；来自发送 id / 序号的组件已在上游另行白名单校验。

#[cfg(unix)]
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
#[cfg(windows)]
use std::os::windows::io::{FromRawHandle as _, RawHandle};
use std::path::{Component, Path};

/// 组件名合法性：`.` / `..`、分隔符、`:`、控制字符一律拒绝（两侧平台共用）。
fn valid_component(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains(':')
        && name.bytes().all(|byte| (0x20..0x7f).contains(&byte))
}

fn components_of(relative: &Path) -> std::io::Result<Vec<String>> {
    let mut components = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                let Some(text) = part.to_str() else {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "附件路径包含非 UTF-8 组件",
                    ));
                };
                if !valid_component(text) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "附件路径包含非法组件",
                    ));
                }
                components.push(text.to_string());
            }
            Component::CurDir => {}
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "附件路径包含非法组件",
                ))
            }
        }
    }
    Ok(components)
}

// ---------------------------------------------------------------------------
// Unix / Android
// ---------------------------------------------------------------------------

#[cfg(unix)]
pub struct DirChain {
    dir: OwnedFd,
}

#[cfg(unix)]
impl DirChain {
    /// 打开 `root`（根本身也用 `O_NOFOLLOW`：被换成链接时立即失败，R15 B4），
    /// 再逐级相对打开 `relative` 的每个组件；任一级不存在即失败。
    pub fn open(root: &Path, relative: &Path) -> std::io::Result<Self> {
        let components = components_of(relative)?;
        let c_root = c_string(root.to_str().ok_or_else(|| invalid("工作区根路径非法"))?);
        let root_fd = unsafe {
            libc::open(
                c_root.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if root_fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut dir = unsafe { OwnedFd::from_raw_fd(root_fd) };
        for name in components {
            let fd = unsafe {
                libc::openat(
                    dir.as_raw_fd(),
                    c_string(&name).as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            dir = unsafe { OwnedFd::from_raw_fd(fd) };
        }
        Ok(DirChain { dir })
    }

    /// 逐级创建 `relative`（`mkdirat`，已存在的组件必须仍是普通目录），返回指向
    /// 最后一级的链。与 [`Self::open`] 的差别只在「不存在则创建」。
    pub fn create_dir_chain(root: &Path, relative: &Path) -> std::io::Result<Self> {
        let components = components_of(relative)?;
        let c_root = c_string(root.to_str().ok_or_else(|| invalid("工作区根路径非法"))?);
        let root_fd = unsafe {
            libc::open(
                c_root.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if root_fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut dir = unsafe { OwnedFd::from_raw_fd(root_fd) };
        for name in components {
            let c_name = c_string(&name);
            let rc =
                unsafe { libc::mkdirat(dir.as_raw_fd(), c_name.as_ptr(), 0o700 as libc::mode_t) };
            if rc != 0
                && std::io::Error::last_os_error().kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(std::io::Error::last_os_error());
            }
            // 无论新建还是已存在，都用 O_NOFOLLOW 相对打开：中间被换成链接立即失败。
            let fd = unsafe {
                libc::openat(
                    dir.as_raw_fd(),
                    c_name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            dir = unsafe { OwnedFd::from_raw_fd(fd) };
        }
        Ok(DirChain { dir })
    }

    /// 在该目录下独占创建文件（`O_CREAT|O_EXCL|O_RDWR|O_NOFOLLOW`，0600）。
    /// `O_RDWR` 让创建方可以**用同一句柄**回读复核（R16-03：O_WRONLY 的句柄读不了）。
    pub fn create_exclusive(&self, name: &str) -> std::io::Result<std::fs::File> {
        assert_component(name)?;
        let fd = unsafe {
            libc::openat(
                self.dir.as_raw_fd(),
                c_string(name).as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::mode_t,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    }

    /// 在该目录下只读打开文件（`O_NOFOLLOW`；目录/设备由 openat 的语义拒绝）。
    pub fn open_read(&self, name: &str) -> std::io::Result<std::fs::File> {
        assert_component(name)?;
        let fd = unsafe {
            libc::openat(
                self.dir.as_raw_fd(),
                c_string(name).as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    }

    /// 删除该目录下的文件（`unlinkat`，不跟随链接；链接条目本身被删除）。
    pub fn remove(&self, name: &str) -> std::io::Result<()> {
        assert_component(name)?;
        let rc = unsafe { libc::unlinkat(self.dir.as_raw_fd(), c_string(name).as_ptr(), 0) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(unix)]
fn invalid(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message)
}

#[cfg(unix)]
fn assert_component(name: &str) -> std::io::Result<()> {
    if valid_component(name) {
        Ok(())
    } else {
        Err(invalid("文件名包含非法字符"))
    }
}

#[cfg(unix)]
fn c_string(value: &str) -> std::ffi::CString {
    // 组件来自已校验的 send_id / index / 文件名：不含 NUL；万一有则用空串让它
    // 在系统调用处失败（而不是在这里 panic）。
    std::ffi::CString::new(value).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Windows：NtCreateFile 相对句柄解析
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod nt {
    #![allow(non_snake_case, non_camel_case_types, non_upper_case_globals)]
    // 最小 FFI 面：只用 ntdll!NtCreateFile 与
    // kernel32!CloseHandle / GetFileInformationByHandleEx / SetFileInformationByHandle。
    use std::path::Path;

    pub const STATUS_OBJECT_NAME_NOT_FOUND: i32 = 0xC0000034u32 as i32;

    pub const FILE_OPEN: u32 = 1;
    pub const FILE_CREATE: u32 = 2;

    pub const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
    pub const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x0000_0020;
    pub const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
    // Windows SDK um/winternl.h：FILE_OPEN_REPARSE_POINT = 0x00200000。
    // 0x00000200 是 FILE_NO_EA_KNOWLEDGE，此前误用（R18-01）。
    pub const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

    pub const FILE_LIST_DIRECTORY: u32 = 0x0000_0001;
    pub const FILE_READ_DATA: u32 = 0x0000_0001;
    pub const FILE_WRITE_DATA: u32 = 0x0000_0002;
    pub const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    pub const DELETE_ACCESS: u32 = 0x0001_0000;
    pub const SYNCHRONIZE: u32 = 0x0010_0000;

    pub const FILE_SHARE_READ: u32 = 0x1;
    pub const FILE_SHARE_WRITE: u32 = 0x2;
    pub const FILE_SHARE_DELETE: u32 = 0x4;

    pub const OBJ_CASE_INSENSITIVE: u32 = 0x40;

    pub const FileAttributeTagInfo: i32 = 9;
    pub const FileDispositionInfo: i32 = 4;
    pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

    #[repr(C)]
    pub struct UNICODE_STRING {
        pub length: u16,
        pub maximum_length: u16,
        pub _pad: u32,
        pub buffer: *mut u16,
    }

    #[repr(C)]
    pub struct IO_STATUS_BLOCK {
        pub status: i32,
        pub _pad: u32,
        pub information: u64,
    }

    #[repr(C)]
    pub struct OBJECT_ATTRIBUTES {
        pub length: u32,
        pub _pad: u32,
        pub root_directory: isize,
        pub object_name: *mut UNICODE_STRING,
        pub attributes: u32,
        pub _pad2: u32,
        pub security_descriptor: *mut core::ffi::c_void,
        pub security_quality_of_service: *mut core::ffi::c_void,
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct FILE_ATTRIBUTE_TAG_INFORMATION {
        pub file_attributes: u32,
        pub reparse_tag: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct FILE_DISPOSITION_INFORMATION {
        pub delete_file: u8,
    }

    #[link(name = "ntdll")]
    extern "system" {
        pub fn NtCreateFile(
            file_handle: *mut isize,
            desired_access: u32,
            object_attributes: *const OBJECT_ATTRIBUTES,
            io_status_block: *mut IO_STATUS_BLOCK,
            allocation_size: *const u64,
            file_attributes: u32,
            share_access: u32,
            create_disposition: u32,
            create_options: u32,
            ea_buffer: *const core::ffi::c_void,
            ea_length: u32,
        ) -> i32;
    }

    extern "system" {
        pub fn CloseHandle(handle: isize) -> i32;
        pub fn GetFileInformationByHandleEx(
            handle: isize,
            info_class: i32,
            info: *mut core::ffi::c_void,
            length: u32,
        ) -> i32;
        pub fn SetFileInformationByHandle(
            handle: isize,
            info_class: i32,
            info: *const core::ffi::c_void,
            length: u32,
        ) -> i32;
    }

    /// 组件名 → `UNICODE_STRING`（引用调用方持有的 UTF-16 缓冲；不含结尾 NUL）。
    pub fn unicode_string(buffer: &mut [u16]) -> UNICODE_STRING {
        let chars = buffer.len();
        UNICODE_STRING {
            length: (chars * 2) as u16,
            maximum_length: (chars * 2) as u16,
            _pad: 0,
            buffer: buffer.as_mut_ptr(),
        }
    }

    /// 打开/创建一个以 `root`（0 = 按 `path` 绝对 NT 路径解析）为锚点的目录。
    /// 总是带 `FILE_OPEN_REPARSE_POINT`：链接/联接被打开为条目本身，随后由调用方
    /// 查 `FileAttributeTagInfo` 拒绝。
    /// - `create=false, open_if=false`：`FILE_OPEN`（不存在即失败）；
    /// - `create=true,  open_if=true`：先 `FILE_OPEN`，`NAME_NOT_FOUND` 时退
    ///   `FILE_CREATE`（独占建链，mkdirat EEXIST 分支的 Windows 等价）。
    pub fn open_dir(
        root: isize,
        path: Option<&[u16]>,
        name: Option<&mut [u16]>,
        create: bool,
        open_if: bool,
    ) -> Result<isize, std::io::Error> {
        let mut name_storage: Option<Vec<u16>>;
        let mut object_name = match (name, path) {
            (Some(buf), _) => unicode_string(buf),
            (None, Some(wide_path)) => {
                name_storage = Some(wide_path.to_vec());
                unicode_string(name_storage.as_mut().unwrap())
            }
            (None, None) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "open_dir 缺少对象名",
                ));
            }
        };
        let mut root_us_storage: Option<Vec<u16>>;
        let mut root_us = None;
        let mut root_handle = 0isize;
        if root == 0 {
            let wide_path = path.expect("根解析需要 path");
            root_us_storage = Some(wide_path.to_vec());
            root_us = Some(unicode_string(root_us_storage.as_mut().unwrap()));
        } else {
            root_handle = root;
        }
        let attributes = OBJECT_ATTRIBUTES {
            length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
            _pad: 0,
            root_directory: root_handle,
            object_name: &mut object_name,
            attributes: OBJ_CASE_INSENSITIVE,
            _pad2: 0,
            security_descriptor: std::ptr::null_mut(),
            security_quality_of_service: std::ptr::null_mut(),
        };
        let _ = root_us; // 根路径以 UNICODE_STRING 形式保活至 NtCreateFile 返回
        let mut iosb = IO_STATUS_BLOCK {
            status: 0,
            _pad: 0,
            information: 0,
        };
        let mut handle = 0isize;
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                &attributes,
                &mut iosb,
                std::ptr::null(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                FILE_OPEN,
                FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
                std::ptr::null(),
                0,
            )
        };
        if status < 0 {
            if !(create && open_if && status == STATUS_OBJECT_NAME_NOT_FOUND) {
                return Err(std::io::Error::from_raw_os_error(status));
            }
            // open_if 语义：不存在则独占创建（并发创建者只有一个成功）。
            let status2 = unsafe {
                NtCreateFile(
                    &mut handle,
                    FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                    &attributes,
                    &mut iosb,
                    std::ptr::null(),
                    0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    FILE_CREATE,
                    FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
                    std::ptr::null(),
                    0,
                )
            };
            if status2 < 0 {
                return Err(std::io::Error::from_raw_os_error(status2));
            }
        }
        Ok(handle)
    }

    /// 句柄必须指向真实目录（不是重解析点）；否则关闭并报错。
    pub fn verify_real_directory(handle: isize) -> std::io::Result<()> {
        let mut info = FILE_ATTRIBUTE_TAG_INFORMATION::default();
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileAttributeTagInfo,
                &mut info as *mut _ as *mut core::ffi::c_void,
                std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            let error = std::io::Error::last_os_error();
            unsafe {
                CloseHandle(handle);
            }
            return Err(error);
        }
        if info.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            unsafe {
                CloseHandle(handle);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "附件目录包含重解析点",
            ));
        }
        Ok(())
    }

    /// 相对打开/创建末端文件，返回 Win32 句柄（调用方负责 CloseHandle）。
    pub fn leaf_handle(
        parent: isize,
        name: &[u16],
        create: bool,
        read: bool,
        delete: bool,
    ) -> Result<isize, std::io::Error> {
        let mut name_buf = name.to_vec();
        let mut object_name = unicode_string(&mut name_buf);
        let attributes = OBJECT_ATTRIBUTES {
            length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
            _pad: 0,
            root_directory: parent,
            object_name: &mut object_name,
            attributes: OBJ_CASE_INSENSITIVE,
            _pad2: 0,
            security_descriptor: std::ptr::null_mut(),
            security_quality_of_service: std::ptr::null_mut(),
        };
        let mut iosb = IO_STATUS_BLOCK {
            status: 0,
            _pad: 0,
            information: 0,
        };
        let mut access = FILE_READ_ATTRIBUTES | SYNCHRONIZE;
        let mut options = FILE_OPEN_REPARSE_POINT;
        if read || create {
            // 创建也授予读权限（R18-01）：暂存写入后要从**同一句柄**回读复核。
            access |= FILE_READ_DATA;
        }
        if create {
            access |= FILE_WRITE_DATA;
            options |= FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT;
        } else if !delete {
            access |= FILE_READ_DATA;
            options |= FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT;
        }
        if delete {
            access |= DELETE_ACCESS;
        }
        let mut handle = 0isize;
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                access,
                &attributes,
                &mut iosb,
                std::ptr::null(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                if create { FILE_CREATE } else { FILE_OPEN },
                options,
                std::ptr::null(),
                0,
            )
        };
        if status < 0 {
            return Err(std::io::Error::from_raw_os_error(status));
        }
        Ok(handle)
    }

    /// 句柄必须指向普通文件（非目录非重解析点）；不合法时关闭并报错。
    pub fn verify_regular_file(handle: isize) -> std::io::Result<()> {
        let mut info = FILE_ATTRIBUTE_TAG_INFORMATION::default();
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileAttributeTagInfo,
                &mut info as *mut _ as *mut core::ffi::c_void,
                std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            let error = std::io::Error::last_os_error();
            unsafe {
                CloseHandle(handle);
            }
            return Err(error);
        }
        if info.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            unsafe {
                CloseHandle(handle);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "附件是重解析点",
            ));
        }
        Ok(())
    }

    /// 用 DELETE 权限句柄标记删除（SetFileInformationByHandle）。
    pub fn mark_delete(handle: isize) -> std::io::Result<()> {
        let info = FILE_DISPOSITION_INFORMATION { delete_file: 1 };
        let ok = unsafe {
            SetFileInformationByHandle(
                handle,
                FileDispositionInfo,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<FILE_DISPOSITION_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    /// 绝对路径 → NT 路径（`\\??\C:\...` / `\\??\UNC\server\share\...`）。
    ///
    /// R18-01：**不做 canonicalize**——它会在我们核验之前就把根上的联接解析掉，
    /// 重解析点检查形同虚设。这里只做绝对化（不跟随链接）。
    pub fn nt_path(path: &Path) -> std::io::Result<Vec<u16>> {
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let text = absolute.to_string_lossy();
        let nt = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            format!(r"\\??\UNC\{}", rest)
        } else if let Some(rest) = text.strip_prefix(r"\\?\") {
            format!(r"\\??\{}", rest)
        } else {
            format!(r"\\??\{}", text)
        };
        let mut wide: Vec<u16> = nt.encode_utf16().collect();
        wide.push(0);
        Ok(wide)
    }
}

#[cfg(windows)]
pub struct DirChain {
    /// 最后一级目录的 NT 句柄（祖先句柄在逐级下钻时已关闭——子句柄独立于父句柄
    /// 存活，替换/改名父目录不影响已打开的子句柄）。Drop 时 CloseHandle。
    dir: isize,
}

#[cfg(windows)]
impl Drop for DirChain {
    fn drop(&mut self) {
        if self.dir != 0 {
            unsafe {
                nt::CloseHandle(self.dir);
            }
            self.dir = 0;
        }
    }
}

#[cfg(windows)]
fn assert_component(name: &str) -> std::io::Result<()> {
    if valid_component(name) {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "文件名包含非法字符",
        ))
    }
}

#[cfg(windows)]
impl DirChain {
    /// 打开根 + 逐级相对打开 `relative`（任何一级缺失即失败）。
    pub fn open(root: &Path, relative: &Path) -> std::io::Result<Self> {
        Self::walk(root, &components_of(relative)?, false)
    }

    /// 逐级创建 `relative`（已存在的组件必须仍是真实目录），返回最后一级的链。
    pub fn create_dir_chain(root: &Path, relative: &Path) -> std::io::Result<Self> {
        Self::walk(root, &components_of(relative)?, true)
    }

    fn walk(root: &Path, components: &[String], create_missing: bool) -> std::io::Result<Self> {
        let root_path = nt::nt_path(root)?;
        let mut current = nt::open_dir(0, Some(&root_path), None, false, false)?;
        // 根本身也要验证（被换成联接时拒绝，R15-06）。
        nt::verify_real_directory(current)?;
        for name in components {
            let mut wide = nt::wide(name);
            // create_missing：缺失即创建（open_if 语义由 open_dir 内部实现）。
            let opened = nt::open_dir(
                current,
                None,
                Some(&mut wide),
                create_missing,
                create_missing,
            );
            // 先摘下当前句柄，避免错误路径泄漏。
            let parent = current;
            current = match opened {
                Ok(handle) => handle,
                Err(error) => {
                    unsafe {
                        nt::CloseHandle(parent);
                    }
                    return Err(error);
                }
            };
            unsafe {
                nt::CloseHandle(parent);
            }
            nt::verify_real_directory(current)?;
        }
        Ok(DirChain { dir: current })
    }

    /// 在该目录下独占创建文件（`FILE_CREATE` 独占创建，打开即带
    /// `FILE_OPEN_REPARSE_POINT`：句柄创建即可回读复核）。
    pub fn create_exclusive(&self, name: &str) -> std::io::Result<std::fs::File> {
        assert_component(name)?;
        let handle = nt::leaf_handle(self.dir, &nt::wide(name), true, false, false)?;
        nt::verify_regular_file(handle)?;
        // NT 句柄即 Win32 句柄：交给 std::fs::File（Drop 时 CloseHandle）。
        Ok(unsafe { std::fs::File::from_raw_handle(handle as RawHandle) })
    }

    /// 在该目录下只读打开文件（重解析点被拒绝；`FILE_NON_DIRECTORY_FILE`）。
    pub fn open_read(&self, name: &str) -> std::io::Result<std::fs::File> {
        assert_component(name)?;
        let handle = nt::leaf_handle(self.dir, &nt::wide(name), false, true, false)?;
        nt::verify_regular_file(handle)?;
        Ok(unsafe { std::fs::File::from_raw_handle(handle as RawHandle) })
    }

    /// 删除该目录下的条目（`FILE_OPEN_REPARSE_POINT` + DELETE：链接条目本身被删，
    /// 不跟随目标——对齐 Unix `unlinkat` 语义）。
    pub fn remove(&self, name: &str) -> std::io::Result<()> {
        assert_component(name)?;
        let handle = nt::leaf_handle(self.dir, &nt::wide(name), false, false, true)?;
        let outcome = nt::mark_delete(handle);
        unsafe {
            nt::CloseHandle(handle);
        }
        outcome
    }
}
