use anyhow::{Context, bail};
use std::{
    collections::BTreeMap,
    env,
    ffi::{OsStr, OsString},
    fs, io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
    },
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    thread,
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_ALREADY_EXISTS, ERROR_BROKEN_PIPE, HANDLE, HANDLE_FLAG_INHERIT, LocalFree,
        SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Security::{
        ACL, DACL_SECURITY_INFORMATION, FreeSid, GetSecurityDescriptorControl,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PRESENT,
        SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, SECURITY_CAPABILITIES, SECURITY_DESCRIPTOR_CONTROL,
        SUB_CONTAINERS_AND_OBJECTS_INHERIT, UNPROTECTED_DACL_SECURITY_INFORMATION,
    },
    Security::{
        Authorization::{
            EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW, NO_MULTIPLE_TRUSTEE,
            SE_FILE_OBJECT, SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID,
            TRUSTEE_IS_USER, TRUSTEE_W,
        },
        Isolation::{CreateAppContainerProfile, DeriveAppContainerSidFromAppContainerName},
    },
    Storage::FileSystem::{
        FILE_DELETE_CHILD, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
        FILE_TRAVERSE, ReadFile,
    },
    System::{
        IO::OVERLAPPED,
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_LIMIT_INFORMATION,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject, TerminateJobObject,
        },
        Pipes::CreatePipe,
        Threading::{
            CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
            DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess,
            InitializeProcThreadAttributeList, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, PROCESS_INFORMATION, ResumeThread,
            STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute, WaitForSingleObject,
        },
    },
};

const APP_CONTAINER_NAME: &str = "Rust1CodingAgentSandbox";
const WORKSPACE_ACCESS: u32 =
    FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE | FILE_DELETE_CHILD;
const TOOL_ACCESS: u32 = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE;
const MAX_OUTPUT_BYTES: usize = 16 * 1024;
const MAX_RUNTIME_MILLIS: u32 = 30_000;

#[derive(Clone, Copy)]
struct AccessRule {
    mask: u32,
    inherit: bool,
}

pub fn run_command(
    workspace: &Path,
    program: &str,
    args: &[String],
    worktree_action: Option<crate::tools::WorktreeAction<'_>>,
) -> anyhow::Result<String> {
    let workspace = fs::canonicalize(workspace).context("Could not resolve working directory")?;
    let git_root = if program == "git" {
        Some(crate::tools::find_git_root(&workspace)?)
    } else {
        None
    };
    let executable = resolve_executable(&workspace, program)?;
    let app_container_sid = AppContainerSid::create()?;
    let access_paths = collect_access_paths(
        &workspace,
        git_root.as_deref(),
        &executable,
        program,
        worktree_action,
    )?;

    let mut grants = Vec::new();
    let execution = (|| {
        for (path, rule) in access_paths {
            grants.push(TemporaryAclGrant::new(
                &path,
                app_container_sid.0,
                rule.mask,
                rule.inherit,
            )?);
        }
        run_in_app_container(
            &workspace,
            git_root.as_deref(),
            &executable,
            args,
            worktree_action,
            app_container_sid.0,
        )
    })();
    let restoration = restore_grants(&mut grants);
    match (execution, restoration) {
        (Ok(output), Ok(())) => Ok(output),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(restore_error)) => Err(error.context(format!(
            "Restoring temporary AppContainer permissions also failed: {restore_error:#}"
        ))),
    }
}

fn collect_access_paths(
    workspace: &Path,
    git_root: Option<&Path>,
    executable: &Path,
    program: &str,
    worktree_action: Option<crate::tools::WorktreeAction<'_>>,
) -> anyhow::Result<BTreeMap<PathBuf, AccessRule>> {
    let mut paths = BTreeMap::new();
    let workspace_writable = program != "git" || worktree_action.is_some();
    add_access_path(
        &mut paths,
        workspace,
        if workspace_writable {
            WORKSPACE_ACCESS
        } else {
            TOOL_ACCESS
        },
        true,
    )?;
    if let Some(git_root) = git_root {
        add_access_path(&mut paths, git_root, TOOL_ACCESS, true)?;
        let metadata = crate::tools::find_git_metadata(git_root)?;
        let metadata_access = if worktree_action.is_some() {
            WORKSPACE_ACCESS
        } else {
            TOOL_ACCESS
        };
        add_access_path(&mut paths, &metadata.git_dir, metadata_access, true)?;
        add_access_path(&mut paths, &metadata.common_dir, metadata_access, true)?;
    }
    if let Some(parent) = executable.parent() {
        if !is_system_path(parent) {
            add_access_path(&mut paths, parent, TOOL_ACCESS, true)?;
        }
    }

    let home = user_home();
    let cargo_home = env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|path| path.join(".cargo")));
    if let Some(cargo_home) = cargo_home {
        for relative in ["bin", "registry", "git"] {
            let path = cargo_home.join(relative);
            if path.exists() {
                add_access_path(&mut paths, &path, TOOL_ACCESS, true)?;
            }
        }
    }
    let rustup_home = env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|path| path.join(".rustup")));
    if let Some(rustup_home) = rustup_home {
        for relative in ["toolchains", "settings.toml"] {
            let path = rustup_home.join(relative);
            if path.exists() {
                add_access_path(&mut paths, &path, TOOL_ACCESS, true)?;
            }
        }
    }
    add_ancestor_traversal(&mut paths)?;
    Ok(paths)
}

fn add_access_path(
    paths: &mut BTreeMap<PathBuf, AccessRule>,
    path: &Path,
    access: u32,
    inherit: bool,
) -> anyhow::Result<()> {
    let canonical = fs::canonicalize(path)
        .with_context(|| format!("Could not resolve sandbox access path {}", path.display()))?;
    if canonical.to_string_lossy().starts_with(r"\\") {
        bail!("network paths are not allowed in the Windows sandbox");
    }
    if !fs::metadata(&canonical)
        .context("Could not inspect sandbox access path")?
        .is_dir()
        && !fs::metadata(&canonical)
            .context("Could not inspect sandbox access path")?
            .is_file()
    {
        bail!("sandbox access path is not a regular file or directory");
    }
    paths
        .entry(canonical)
        .and_modify(|existing| {
            existing.mask |= access;
            existing.inherit |= inherit;
        })
        .or_insert(AccessRule {
            mask: access,
            inherit,
        });
    Ok(())
}

fn add_ancestor_traversal(paths: &mut BTreeMap<PathBuf, AccessRule>) -> anyhow::Result<()> {
    let Some(home) = user_home() else {
        return Ok(());
    };
    let home = fs::canonicalize(home).context("Could not resolve user profile path")?;
    let targets = paths.keys().cloned().collect::<Vec<_>>();
    for target in targets {
        let mut ancestor = target.parent();
        while let Some(path) = ancestor {
            if !path.starts_with(&home) {
                break;
            }
            add_access_path(paths, path, FILE_TRAVERSE, false)?;
            if path == home {
                break;
            }
            ancestor = path.parent();
        }
    }
    Ok(())
}

fn is_system_path(path: &Path) -> bool {
    let Some(system_root) = env::var_os("SystemRoot")
        .map(PathBuf::from)
        .and_then(|system_root| fs::canonicalize(system_root).ok())
    else {
        return false;
    };
    fs::canonicalize(path)
        .ok()
        .is_some_and(|path| path.starts_with(system_root))
}

fn create_pipe() -> anyhow::Result<(OwnedHandle, OwnedHandle)> {
    let mut read = null_mut();
    let mut write = null_mut();
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    if unsafe { CreatePipe(&mut read, &mut write, &attributes, 0) } == 0 {
        return Err(io::Error::last_os_error()).context("Could not create sandbox process pipe");
    }
    Ok((owned_handle(read)?, owned_handle(write)?))
}

fn owned_handle(handle: HANDLE) -> anyhow::Result<OwnedHandle> {
    if handle.is_null() || handle as isize == -1 {
        bail!("Windows returned an invalid sandbox handle");
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle as RawHandle) })
}

fn set_inheritable(handle: HANDLE, inheritable: bool) -> anyhow::Result<()> {
    let flags = if inheritable { HANDLE_FLAG_INHERIT } else { 0 };
    if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, flags) } == 0 {
        return Err(io::Error::last_os_error()).context("Could not set sandbox pipe inheritance");
    }
    Ok(())
}

fn read_pipe(handle: HANDLE) -> io::Result<String> {
    let mut output = Vec::with_capacity(MAX_OUTPUT_BYTES);
    let mut buffer = [0u8; 4096];
    let mut truncated = false;
    loop {
        let mut read = 0u32;
        if unsafe {
            ReadFile(
                handle,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                &mut read,
                null_mut::<OVERLAPPED>(),
            )
        } == 0
        {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) {
                break;
            }
            return Err(error);
        }
        if read == 0 {
            break;
        }
        let remaining = MAX_OUTPUT_BYTES.saturating_sub(output.len());
        output.extend_from_slice(&buffer[..(read as usize).min(remaining)]);
        truncated |= read as usize > remaining;
    }
    let mut output = String::from_utf8_lossy(&output).into_owned();
    if truncated {
        output.push_str("\n... output truncated at 16 KiB");
    }
    Ok(output)
}

fn resolve_executable(workspace: &Path, program: &str) -> anyhow::Result<PathBuf> {
    if program.starts_with("./") || program.starts_with(".\\") {
        let relative = program
            .strip_prefix("./")
            .or_else(|| program.strip_prefix(".\\"))
            .context("Invalid workspace executable path")?;
        return resolve_executable_file(&workspace.join(relative));
    }
    let path_value = env::var_os("PATH").unwrap_or_default();
    for directory in env::split_paths(&path_value) {
        if let Ok(path) = resolve_executable_file(&directory.join(program)) {
            return Ok(path);
        }
    }
    bail!("Could not find allowlisted program `{program}` on PATH")
}

fn resolve_executable_file(path: &Path) -> anyhow::Result<PathBuf> {
    let candidates = if path.extension().is_some() {
        vec![path.to_path_buf()]
    } else {
        vec![path.to_path_buf(), path.with_extension("exe")]
    };
    for candidate in candidates {
        if let Ok(path) = fs::canonicalize(&candidate) {
            if path.is_file() {
                return Ok(path);
            }
        }
    }
    bail!("Sandbox executable does not exist: {}", path.display())
}

fn environment_block(workspace: &Path, executable: &Path) -> anyhow::Result<Vec<u16>> {
    let home = user_home().context("Could not find the Windows user profile")?;
    let cargo_home = env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".cargo"));
    let rustup_home = env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".rustup"));
    let path = sandbox_path(executable, &cargo_home, &rustup_home)?;
    let mut entries = BTreeMap::<String, OsString>::new();
    for key in ["SystemRoot", "WINDIR", "PATHEXT"] {
        if let Some(value) = env::var_os(key) {
            entries.insert(key.to_ascii_uppercase(), value);
        }
    }
    entries.insert("CARGO_HOME".to_owned(), cargo_home.into_os_string());
    entries.insert("CARGO_NET_OFFLINE".to_owned(), OsString::from("true"));
    entries.insert("GIT_CONFIG_GLOBAL".to_owned(), OsString::from("NUL"));
    entries.insert("GIT_CONFIG_NOSYSTEM".to_owned(), OsString::from("1"));
    entries.insert("HOME".to_owned(), workspace.as_os_str().to_owned());
    entries.insert("PATH".to_owned(), path);
    entries.insert("RUSTUP_HOME".to_owned(), rustup_home.into_os_string());
    entries.insert("TEMP".to_owned(), workspace.as_os_str().to_owned());
    entries.insert("TMP".to_owned(), workspace.as_os_str().to_owned());
    let mut block = Vec::new();
    for (key, value) in entries {
        block.extend(OsStr::new(&format!("{key}=")).encode_wide());
        block.extend(value.encode_wide());
        block.push(0);
    }
    block.push(0);
    if block.len() == 1 {
        block.push(0);
    }
    Ok(block)
}

fn sandbox_path(
    executable: &Path,
    cargo_home: &Path,
    rustup_home: &Path,
) -> anyhow::Result<OsString> {
    let mut paths = BTreeMap::<PathBuf, ()>::new();
    if let Some(parent) = executable.parent() {
        paths.insert(parent.to_path_buf(), ());
    }
    let cargo_bin = cargo_home.join("bin");
    if cargo_bin.is_dir() {
        paths.insert(cargo_bin, ());
    }
    if let Some(system_root) = env::var_os("SystemRoot").map(PathBuf::from) {
        let system32 = system_root.join("System32");
        if system32.is_dir() {
            paths.insert(system32, ());
        }
    }
    for path in env::split_paths(&env::var_os("PATH").unwrap_or_default()) {
        if is_system_path(&path) {
            paths.insert(path, ());
        }
    }
    let toolchains = rustup_home.join("toolchains");
    if toolchains.is_dir() {
        for entry in fs::read_dir(toolchains).context("Could not inspect Rust toolchains")? {
            let bin = entry?.path().join("bin");
            if bin.is_dir() {
                paths.insert(bin, ());
            }
        }
    }
    env::join_paths(paths.into_keys()).context("Could not construct sandbox PATH")
}

fn push_quoted_arg(command_line: &mut Vec<u16>, value: &OsStr) -> anyhow::Result<()> {
    let wide: Vec<u16> = value.encode_wide().collect();
    if wide.contains(&0) {
        bail!("Windows command arguments cannot contain NUL bytes");
    }
    command_line.push(b'"' as u16);
    let mut backslashes = 0usize;
    for character in wide {
        if character == b'\\' as u16 {
            backslashes += 1;
        } else if character == b'"' as u16 {
            command_line.extend(std::iter::repeat_n(b'\\' as u16, backslashes * 2 + 1));
            command_line.push(character);
            backslashes = 0;
        } else {
            command_line.extend(std::iter::repeat_n(b'\\' as u16, backslashes));
            command_line.push(character);
            backslashes = 0;
        }
    }
    command_line.extend(std::iter::repeat_n(b'\\' as u16, backslashes * 2));
    command_line.push(b'"' as u16);
    Ok(())
}

fn to_wide(value: &OsStr) -> anyhow::Result<Vec<u16>> {
    let wide: Vec<u16> = value.encode_wide().collect();
    if wide.contains(&0) {
        bail!("Windows paths cannot contain NUL characters");
    }
    Ok(wide.into_iter().chain(std::iter::once(0)).collect())
}

fn user_home() -> Option<PathBuf> {
    env::var_os("USERPROFILE").map(PathBuf::from)
}

fn run_in_app_container(
    workspace: &Path,
    git_root: Option<&Path>,
    executable: &Path,
    args: &[String],
    worktree_action: Option<crate::tools::WorktreeAction<'_>>,
    app_container_sid: PSID,
) -> anyhow::Result<String> {
    let command_args = match worktree_action {
        Some(crate::tools::WorktreeAction::Add(name)) => vec![
            "-c".to_owned(),
            crate::tools::git_hooks_disabled_path().to_owned(),
            "worktree".to_owned(),
            "add".to_owned(),
            "--detach".to_owned(),
            workspace
                .join(".agent-worktrees")
                .join(name)
                .to_string_lossy()
                .into_owned(),
            "HEAD".to_owned(),
        ],
        Some(crate::tools::WorktreeAction::Remove(name)) => vec![
            "-c".to_owned(),
            crate::tools::git_hooks_disabled_path().to_owned(),
            "worktree".to_owned(),
            "remove".to_owned(),
            workspace
                .join(".agent-worktrees")
                .join(name)
                .to_string_lossy()
                .into_owned(),
        ],
        None => args.to_vec(),
    };
    let current_directory = git_root.unwrap_or(workspace);
    let mut command_line = Vec::new();
    push_quoted_arg(&mut command_line, executable.as_os_str())?;
    for arg in &command_args {
        command_line.push(b' ' as u16);
        push_quoted_arg(&mut command_line, OsStr::new(arg))?;
    }
    command_line.push(0);
    let executable_wide = to_wide(executable.as_os_str())?;
    let mut current_directory_wide = to_wide(current_directory.as_os_str())?;
    let mut environment = environment_block(workspace, executable)?;

    let (stdin_read, stdin_write) = create_pipe()?;
    let (stdout_read, stdout_write) = create_pipe()?;
    let (stderr_read, stderr_write) = create_pipe()?;
    set_inheritable(stdin_write.as_raw_handle() as HANDLE, false)?;
    set_inheritable(stdout_read.as_raw_handle() as HANDLE, false)?;
    set_inheritable(stderr_read.as_raw_handle() as HANDLE, false)?;
    let inherited_handles = [
        stdin_read.as_raw_handle() as HANDLE,
        stdout_write.as_raw_handle() as HANDLE,
        stderr_write.as_raw_handle() as HANDLE,
    ];

    let attributes = ProcessAttributeList::new(2)?;
    let capabilities = SECURITY_CAPABILITIES {
        AppContainerSid: app_container_sid,
        Capabilities: null_mut(),
        CapabilityCount: 0,
        Reserved: 0,
    };
    attributes.update(
        PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
        &capabilities as *const SECURITY_CAPABILITIES as *const _,
        std::mem::size_of::<SECURITY_CAPABILITIES>(),
    )?;
    attributes.update(
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
        inherited_handles.as_ptr() as *const _,
        std::mem::size_of_val(&inherited_handles),
    )?;

    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = stdin_read.as_raw_handle() as HANDLE;
    startup.StartupInfo.hStdOutput = stdout_write.as_raw_handle() as HANDLE;
    startup.StartupInfo.hStdError = stderr_write.as_raw_handle() as HANDLE;
    startup.lpAttributeList = attributes.list;

    let job = create_job()?;
    let mut process_info = PROCESS_INFORMATION::default();
    let created = unsafe {
        CreateProcessW(
            executable_wide.as_ptr(),
            command_line.as_mut_ptr(),
            null_mut(),
            null_mut(),
            1,
            CREATE_NO_WINDOW
                | CREATE_SUSPENDED
                | CREATE_UNICODE_ENVIRONMENT
                | EXTENDED_STARTUPINFO_PRESENT,
            environment.as_mut_ptr().cast(),
            current_directory_wide.as_mut_ptr(),
            &startup.StartupInfo,
            &mut process_info,
        )
    };
    if created == 0 {
        return Err(io::Error::last_os_error()).context("Could not start AppContainer process");
    }
    let process = unsafe { OwnedHandle::from_raw_handle(process_info.hProcess as RawHandle) };
    let thread_handle = unsafe { OwnedHandle::from_raw_handle(process_info.hThread as RawHandle) };
    drop(stdin_read);
    drop(stdin_write);
    drop(stdout_write);
    drop(stderr_write);

    if unsafe { AssignProcessToJobObject(job.as_raw_handle() as HANDLE, process_info.hProcess) }
        == 0
    {
        unsafe {
            windows_sys::Win32::System::Threading::TerminateProcess(process_info.hProcess, 1);
        }
        return Err(io::Error::last_os_error()).context("Could not assign AppContainer job");
    }
    if unsafe { ResumeThread(process_info.hThread) } == u32::MAX {
        unsafe {
            TerminateJobObject(job.as_raw_handle() as HANDLE, 1);
        }
        return Err(io::Error::last_os_error()).context("Could not resume AppContainer process");
    }

    let stdout_reader = thread::spawn(move || read_pipe(stdout_read.as_raw_handle() as HANDLE));
    let stderr_reader = thread::spawn(move || read_pipe(stderr_read.as_raw_handle() as HANDLE));
    let wait =
        unsafe { WaitForSingleObject(process.as_raw_handle() as HANDLE, MAX_RUNTIME_MILLIS) };
    if wait == WAIT_TIMEOUT {
        unsafe {
            TerminateJobObject(job.as_raw_handle() as HANDLE, 1);
        }
        unsafe { WaitForSingleObject(process.as_raw_handle() as HANDLE, u32::MAX) };
        drop(job);
        let _ = stdout_reader.join();
        let _ = stderr_reader.join();
        bail!("sandboxed command timed out after 30 seconds");
    }
    if wait != WAIT_OBJECT_0 {
        unsafe {
            TerminateJobObject(job.as_raw_handle() as HANDLE, 1);
        }
        drop(job);
        let _ = stdout_reader.join();
        let _ = stderr_reader.join();
        return Err(io::Error::last_os_error()).context("Could not wait for AppContainer process");
    }
    let mut exit_code = 0u32;
    if unsafe { GetExitCodeProcess(process.as_raw_handle() as HANDLE, &mut exit_code) } == 0 {
        return Err(io::Error::last_os_error()).context("Could not read sandbox process status");
    }
    drop(thread_handle);
    drop(process);
    drop(job);
    let stdout = stdout_reader
        .join()
        .map_err(|_| anyhow::anyhow!("Sandbox stdout reader panicked"))??;
    let stderr = stderr_reader
        .join()
        .map_err(|_| anyhow::anyhow!("Sandbox stderr reader panicked"))??;
    Ok(format!(
        "Exit status: {exit_code}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    ))
}

fn create_job() -> anyhow::Result<OwnedHandle> {
    let job = unsafe { CreateJobObjectW(null_mut(), null()) };
    let job = owned_handle(job).context("Could not create sandbox job object")?;
    let limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
        BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION {
            LimitFlags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
            ActiveProcessLimit: 64,
            ..Default::default()
        },
        ..Default::default()
    };
    if unsafe {
        SetInformationJobObject(
            job.as_raw_handle() as HANDLE,
            JobObjectExtendedLimitInformation,
            &limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error()).context("Could not configure sandbox job limits");
    }
    Ok(job)
}

struct AppContainerSid(PSID);

impl AppContainerSid {
    fn create() -> anyhow::Result<Self> {
        let name = to_wide(OsStr::new(APP_CONTAINER_NAME))?;
        let display = to_wide(OsStr::new("Rust1 coding agent sandbox"))?;
        let description = to_wide(OsStr::new(
            "Network-isolated sandbox for approved coding-agent commands",
        ))?;
        let mut sid = null_mut();
        let result = unsafe {
            CreateAppContainerProfile(
                name.as_ptr(),
                display.as_ptr(),
                description.as_ptr(),
                null_mut(),
                0,
                &mut sid,
            )
        };
        if result == 0 {
            return Ok(Self(sid));
        }
        if result == hresult_from_win32(ERROR_ALREADY_EXISTS) {
            let result =
                unsafe { DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &mut sid) };
            if result == 0 {
                return Ok(Self(sid));
            }
        }
        bail!("Could not create Windows AppContainer profile: HRESULT {result:#x}");
    }
}

impl Drop for AppContainerSid {
    fn drop(&mut self) {
        unsafe {
            FreeSid(self.0);
        }
    }
}

fn hresult_from_win32(error: u32) -> i32 {
    if error == 0 {
        0
    } else {
        ((error & 0x0000_FFFF) | 0x8007_0000) as i32
    }
}

struct TemporaryAclGrant {
    path: Vec<u16>,
    original_dacl: *mut ACL,
    descriptor: PSECURITY_DESCRIPTOR,
    added_dacl: *mut ACL,
    security_information: u32,
    active: bool,
}

impl TemporaryAclGrant {
    fn new(path: &Path, sid: PSID, access: u32, inherit_children: bool) -> anyhow::Result<Self> {
        let metadata = fs::metadata(path).context("Could not inspect ACL target")?;
        let inherit = if metadata.is_dir() && inherit_children {
            SUB_CONTAINERS_AND_OBJECTS_INHERIT
        } else {
            0
        };
        let mut path = to_wide(path.as_os_str())?;
        let mut owner = null_mut();
        let mut group = null_mut();
        let mut dacl = null_mut();
        let mut sacl = null_mut();
        let mut descriptor = null_mut();
        let result = unsafe {
            GetNamedSecurityInfoW(
                path.as_mut_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                &mut owner,
                &mut group,
                &mut dacl,
                &mut sacl,
                &mut descriptor,
            )
        };
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result as i32))
                .context("Could not read existing workspace permissions");
        }
        let mut control = SECURITY_DESCRIPTOR_CONTROL::default();
        let mut revision = 0;
        if unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) } == 0 {
            unsafe {
                LocalFree(descriptor);
            }
            return Err(io::Error::last_os_error())
                .context("Could not inspect existing workspace permissions");
        }
        if control & SE_DACL_PRESENT == 0 {
            unsafe {
                LocalFree(descriptor);
            }
            bail!("refusing to alter a path without an explicit DACL");
        }
        let security_information = DACL_SECURITY_INFORMATION
            | if control & SE_DACL_PROTECTED != 0 {
                PROTECTED_DACL_SECURITY_INFORMATION
            } else {
                UNPROTECTED_DACL_SECURITY_INFORMATION
            };
        let trustee = TRUSTEE_W {
            pMultipleTrustee: null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_USER,
            ptstrName: sid.cast(),
        };
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: access,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: inherit,
            Trustee: trustee,
        };
        let mut added_dacl = null_mut();
        let result = unsafe { SetEntriesInAclW(1, &entry, dacl, &mut added_dacl) };
        if result != 0 {
            unsafe {
                LocalFree(descriptor);
            }
            return Err(io::Error::from_raw_os_error(result as i32))
                .context("Could not prepare temporary AppContainer permissions");
        }
        let result = unsafe {
            SetNamedSecurityInfoW(
                path.as_mut_ptr(),
                SE_FILE_OBJECT,
                security_information,
                null_mut(),
                null_mut(),
                added_dacl,
                null_mut(),
            )
        };
        if result != 0 {
            unsafe {
                LocalFree(added_dacl.cast());
                LocalFree(descriptor);
            }
            return Err(io::Error::from_raw_os_error(result as i32))
                .context("Could not grant temporary AppContainer permissions");
        }
        Ok(Self {
            path,
            original_dacl: dacl,
            descriptor,
            added_dacl,
            security_information,
            active: true,
        })
    }

    fn restore(&mut self) -> anyhow::Result<()> {
        if !self.active {
            return Ok(());
        }
        let result = unsafe {
            SetNamedSecurityInfoW(
                self.path.as_mut_ptr(),
                SE_FILE_OBJECT,
                self.security_information,
                null_mut(),
                null_mut(),
                self.original_dacl,
                null_mut(),
            )
        };
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result as i32))
                .context("Could not restore original workspace permissions");
        }
        self.active = false;
        unsafe {
            LocalFree(self.added_dacl.cast());
            LocalFree(self.descriptor);
        }
        Ok(())
    }
}

impl Drop for TemporaryAclGrant {
    fn drop(&mut self) {
        if self.active {
            unsafe {
                SetNamedSecurityInfoW(
                    self.path.as_mut_ptr(),
                    SE_FILE_OBJECT,
                    self.security_information,
                    null_mut(),
                    null_mut(),
                    self.original_dacl,
                    null_mut(),
                );
                LocalFree(self.added_dacl.cast());
                LocalFree(self.descriptor);
            }
        }
    }
}

fn restore_grants(grants: &mut [TemporaryAclGrant]) -> anyhow::Result<()> {
    let mut failures = Vec::new();
    for grant in grants.iter_mut().rev() {
        if let Err(error) = grant.restore() {
            failures.push(format!("{error:#}"));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        bail!("{}", failures.join("; "));
    }
}

struct ProcessAttributeList {
    list: *mut std::ffi::c_void,
    _storage: Vec<usize>,
}

impl ProcessAttributeList {
    fn new(attribute_count: u32) -> anyhow::Result<Self> {
        let mut byte_count = 0usize;
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), attribute_count, 0, &mut byte_count);
        }
        if byte_count == 0 {
            return Err(io::Error::last_os_error())
                .context("Could not size process attribute list");
        }
        let mut storage = vec![0usize; byte_count.div_ceil(std::mem::size_of::<usize>())];
        let list = storage.as_mut_ptr().cast();
        if unsafe { InitializeProcThreadAttributeList(list, attribute_count, 0, &mut byte_count) }
            == 0
        {
            return Err(io::Error::last_os_error())
                .context("Could not initialize process attribute list");
        }
        Ok(Self {
            list,
            _storage: storage,
        })
    }

    fn update(
        &self,
        attribute: usize,
        value: *const std::ffi::c_void,
        size: usize,
    ) -> anyhow::Result<()> {
        if unsafe {
            UpdateProcThreadAttribute(self.list, 0, attribute, value, size, null_mut(), null_mut())
        } == 0
        {
            return Err(io::Error::last_os_error())
                .context("Could not configure AppContainer process attributes");
        }
        Ok(())
    }
}

impl Drop for ProcessAttributeList {
    fn drop(&mut self) {
        unsafe {
            DeleteProcThreadAttributeList(self.list);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::run_command;
    use std::fs;

    fn write_from_cmd(workspace: &std::path::Path, destination: &str) {
        let command = format!("echo sandbox-marker> {destination}");
        run_command(workspace, "cmd.exe", &["/C".to_owned(), command], None)
            .expect("sandboxed command should launch");
    }

    #[test]
    fn appcontainer_command_is_limited_to_workspace_writes() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let workspace = temp.path().join("workspace");
        fs::create_dir(&workspace).expect("workspace directory");
        let inside = workspace.join("inside.txt");
        let outside = temp.path().join("outside.txt");

        write_from_cmd(&workspace, "inside.txt");
        write_from_cmd(&workspace, r"..\outside.txt");

        assert_eq!(
            fs::read_to_string(inside).expect("sandbox should write inside workspace"),
            "sandbox-marker\r\n"
        );
        assert!(
            !outside.exists(),
            "AppContainer should not write outside the workspace"
        );
    }
}
