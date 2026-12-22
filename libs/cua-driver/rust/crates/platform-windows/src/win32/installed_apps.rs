// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows installed-app enumeration.
//!
//! Two sources:
//!
//! 1. **Start Menu shortcuts**: walks `[CSIDL_COMMON_PROGRAMS]\` and
//!    `[CSIDL_PROGRAMS]\` recursively, resolves each `.lnk` via
//!    `IShellLinkW::GetPath`, and emits one entry per `.exe` target.
//!
//! 2. **UWP / packaged apps**: queries WinRT
//!    `PackageManager::FindPackagesByUserSecurityIdWithPackageTypes("", Main)` for
//!    every `Main` package installed for the current user. Builds the
//!    `shell:appsFolder\{PackageFamilyName}!{AppId}` launch token so
//!    callers can hand it to `launch_app`; `{AppId}` falls back to `App`
//!    when the package manifest does not surface a specific
//!    Application.Id.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, SystemTime};

use cua_driver_core::single_flight::SingleFlight;
use windows::core::{Interface, PCWSTR};
use windows::ApplicationModel::Package;
use windows::Win32::Foundation::MAX_PATH;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED, STGM,
};
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

/// Parsed metadata for an installed Windows application.
#[derive(Debug, Clone)]
pub struct InstalledApp {
    /// Display name. For Start-Menu apps: the `.lnk` basename (sans extension).
    /// For UWP apps: the package `DisplayName` from the manifest, falling back
    /// to the package family name when not surfaced.
    pub name: String,
    /// Stable identifier. For Start-Menu apps: the resolved `.exe` path.
    /// For UWP apps: the package family name (e.g. `Microsoft.WindowsCalculator_8wekyb3d8bbwe`).
    pub bundle_id: String,
    /// `"desktop"` for `.lnk`-backed apps, `"uwp"` for packaged apps.
    pub kind: String,
    /// What `launch_app(path=...)` would consume.
    ///   - Desktop: absolute `.exe` path, plus any commandline arguments the
    ///     source `.lnk` carries (e.g.
    ///     `"C:\\Path\\chrome.exe" --profile-directory="Profile 2"`).
    ///     The exe path is quoted when it contains whitespace.
    ///   - UWP: `shell:appsFolder\{PackageFamilyName}!{AppId}` — `{AppId}`
    ///     falls back to `App` when the package manifest doesn't surface a
    ///     specific `Application.Id`.
    pub launch_path: String,
    /// RFC3339 mtime of the launcher (`.lnk` for desktop, package install
    /// path for UWP), when readable; `None` otherwise.
    pub last_used: Option<String>,
}

/// What earlier scans resolved, by source, each with the stamp its source had
/// then. An entry counts only while the source still has that stamp. A scan
/// replaces the map with the sources it found, so it never holds more than
/// what is installed.
struct ScanCache<K, S, V>(Mutex<Arc<HashMap<K, (S, V)>>>);

impl<K: std::hash::Hash + Eq, S: PartialEq, V: Clone> ScanCache<K, S, V> {
    fn load(&self) -> Arc<HashMap<K, (S, V)>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn store(&self, entries: HashMap<K, (S, V)>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Arc::new(entries);
    }
}

fn cached<K: std::hash::Hash + Eq, S: PartialEq, V: Clone>(
    entries: &HashMap<K, (S, V)>,
    key: &K,
    stamp: &S,
) -> Option<V> {
    entries
        .get(key)
        .filter(|(known, _)| known == stamp)
        .map(|(_, value)| value.clone())
}

/// Identifies one state of a file: a rewrite changes its time or its size.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    modified: SystemTime,
    len: u64,
}

impl FileStamp {
    fn of(metadata: &std::fs::Metadata) -> Option<Self> {
        Some(Self {
            modified: metadata.modified().ok()?,
            len: metadata.len(),
        })
    }
}

/// Threads one scan reads shortcuts or packages on. Nearly all of that time
/// is spent waiting for the shell and the package repository.
const READERS: usize = 4;

/// Run `read` over `items` in parts, on a few threads, keeping their order.
fn read_in_parts<T: Sync, R: Send>(items: &[T], read: impl Fn(&[T]) -> Vec<R> + Sync) -> Vec<R> {
    // Smaller parts than one per thread, because some items take far longer.
    let share = items.len().div_ceil(READERS * 4).max(1);
    let parts = Mutex::new(items.chunks(share).enumerate());
    let results = Mutex::new(Vec::new());
    let work = || loop {
        let part = parts.lock().unwrap_or_else(PoisonError::into_inner).next();
        let Some((number, part)) = part else { break };
        let result = read(part);
        results
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((number, result));
    };
    thread::scope(|scope| {
        for _ in 1..READERS.min(items.len()) {
            // This thread also works, so a thread that does not start only
            // costs time.
            let _ = thread::Builder::new().spawn_scoped(scope, work);
        }
        work();
    });
    let mut results = results.into_inner().unwrap_or_else(PoisonError::into_inner);
    results.sort_by_key(|(number, _)| *number);
    results.into_iter().flat_map(|(_, result)| result).collect()
}

/// Aggregate Start-Menu shortcuts and UWP packages into one list.
///
/// Errors from either source are swallowed — the goal is best-effort
/// enumeration, not a guaranteed-complete catalog.
pub fn list_installed_apps() -> Vec<InstalledApp> {
    let read_packages = || {
        let t1 = std::time::Instant::now();
        let uwp = scan_uwp_packages();
        tracing::debug!(target: "installed_apps", "scan_uwp_packages: {} entries ({}ms)", uwp.len(), t1.elapsed().as_millis());
        uwp
    };
    let (mut out, uwp) = thread::scope(|scope| {
        let uwp = thread::Builder::new().spawn_scoped(scope, read_packages);
        let t0 = std::time::Instant::now();
        let sm = scan_start_menu();
        tracing::debug!(target: "installed_apps", "scan_start_menu: {} entries ({}ms)", sm.len(), t0.elapsed().as_millis());
        let uwp = match uwp {
            Ok(uwp) => uwp.join().unwrap_or_default(),
            Err(_) => read_packages(),
        };
        (sm, uwp)
    });
    out.extend(uwp);

    // Dedupe by (kind, bundle_id) — Start Menu may list both a per-user and a
    // machine-wide shortcut for the same .exe target.
    let mut seen = std::collections::HashSet::new();
    out.retain(|a| seen.insert((a.kind.clone(), a.bundle_id.clone())));
    out.sort_by(app_sort_key);
    out
}

fn app_sort_key(a: &InstalledApp, b: &InstalledApp) -> std::cmp::Ordering {
    // Keep recently-used apps near the top when we can infer usage recency.
    // Sort by LastAccessTime, with deterministic name-based fallback.
    match (a.last_used.as_deref(), b.last_used.as_deref()) {
        (Some(ax), Some(bx)) => bx
            .cmp(ax)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
    }
}

// ── Start Menu (.lnk) scan ───────────────────────────────────────────────────

/// A shortcut's app, `None` when it does not start an `.exe`.
type Shortcuts = HashMap<PathBuf, (FileStamp, Option<InstalledApp>)>;

fn scan_start_menu() -> Vec<InstalledApp> {
    static SHORTCUTS: OnceLock<ScanCache<PathBuf, FileStamp, Option<InstalledApp>>> =
        OnceLock::new();
    let cache = SHORTCUTS.get_or_init(|| ScanCache(Mutex::default()));
    let (out, found) = scan_shortcuts(&start_menu_roots(), &cache.load());
    cache.store(found);
    out
}

/// The apps of every shortcut below `roots`, reading only those that `known`
/// does not hold in their current state.
fn scan_shortcuts(roots: &[PathBuf], known: &Shortcuts) -> (Vec<InstalledApp>, Shortcuts) {
    let mut links = Vec::new();
    for root in roots {
        let _ = walk_for_lnks(root, &mut links);
    }
    let is_known = |link: &Link| {
        let stamp = link.stamp.as_ref()?;
        cached(known, &link.path, stamp)
    };
    let unread: Vec<&Link> = links
        .iter()
        .filter(|link| is_known(link).is_none())
        .collect();
    let mut read = read_in_parts(&unread, resolve_links).into_iter();

    let mut out = Vec::new();
    let mut found = HashMap::with_capacity(links.len());
    for link in links {
        let app = match is_known(&link) {
            Some(app) => app,
            // A failed read is not remembered: the next scan tries again.
            None => match read.next() {
                Some(Some(app)) => app,
                _ => continue,
            },
        };
        out.extend(app.clone());
        if let Some(stamp) = link.stamp {
            found.insert(link.path, (stamp, app));
        }
    }
    (out, found)
}

/// Resolve each shortcut; the outer `None` marks one that could not be read.
fn resolve_links(links: &[&Link]) -> Vec<Option<Option<InstalledApp>>> {
    // COM init for IShellLinkW. Best-effort — if Apartment-threaded init
    // fails (already-initialized as MTA on this thread), the calls below
    // still succeed because IShellLinkW is registered for both apartments.
    let init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let apps = links
        .iter()
        .map(|link| resolve_lnk(&link.path).ok())
        .collect();
    if init.is_ok() {
        unsafe { CoUninitialize() };
    }
    apps
}

fn start_menu_roots() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(p) = std::env::var("ProgramData") {
        // CSIDL_COMMON_PROGRAMS — machine-wide Start Menu.
        out.push(PathBuf::from(format!(
            "{p}\\Microsoft\\Windows\\Start Menu\\Programs"
        )));
    }
    if let Ok(p) = std::env::var("APPDATA") {
        // CSIDL_PROGRAMS — per-user Start Menu.
        out.push(PathBuf::from(format!(
            "{p}\\Microsoft\\Windows\\Start Menu\\Programs"
        )));
    }
    out
}

/// A `.lnk` file and its current state, when that is readable.
struct Link {
    path: PathBuf,
    stamp: Option<FileStamp>,
}

fn walk_for_lnks(dir: &Path, links: &mut Vec<Link>) -> std::io::Result<()> {
    let entries = std::fs::read_dir(dir)?;
    for entry in entries.flatten() {
        let path = entry.path();
        // The directory listing already carries the metadata. Only a link
        // needs a look at what it points to.
        let metadata = match entry.metadata() {
            Ok(metadata) if !metadata.is_symlink() => Some(metadata),
            _ => std::fs::metadata(&path).ok(),
        };
        if metadata.as_ref().is_some_and(std::fs::Metadata::is_dir) {
            let _ = walk_for_lnks(&path, links);
            continue;
        }
        if path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.eq_ignore_ascii_case("lnk"))
            != Some(true)
        {
            continue;
        }
        let stamp = metadata.as_ref().and_then(FileStamp::of);
        links.push(Link { path, stamp });
    }
    Ok(())
}

/// Resolve a `.lnk` to its target via IShellLinkW. Returns `None` if the
/// target isn't a `.exe`.
///
/// The `launch_path` is the full commandline — the resolved executable path
/// followed by `IShellLinkW::GetArguments` when non-empty. Many real-world
/// shortcuts encode behavior in their arguments (Chrome profile launchers,
/// per-workspace VS Code shortcuts), so dropping the args would break
/// `launch_app(path=...)` round-trips. The `bundle_id` stays as the exe
/// path alone so the by-basename merge logic in list_apps still works.
fn resolve_lnk(lnk_path: &Path) -> windows::core::Result<Option<InstalledApp>> {
    let (target, args) = unsafe { read_lnk_target(lnk_path) }?;
    if target.is_empty() {
        // The shell reports success without a target when it finds none now.
        return Err(windows::Win32::Foundation::ERROR_FILE_NOT_FOUND.into());
    }
    if !target.to_ascii_lowercase().ends_with(".exe") {
        return Ok(None);
    }
    let name = lnk_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_owned();
    if name.is_empty() {
        return Ok(None);
    }

    let last_used = std::fs::metadata(lnk_path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| cua_driver_core::timestamp::unix_secs_to_rfc3339(d.as_secs() as i64));

    let launch_path = if args.trim().is_empty() {
        target.clone()
    } else {
        // Quote the exe path if it contains whitespace so a shell-style
        // parse round-trips correctly. Arguments are passed through as
        // received from the shortcut — Windows preserves their own quoting.
        let exe_token = if target.contains(' ') {
            format!("\"{target}\"")
        } else {
            target.clone()
        };
        format!("{exe_token} {}", args.trim())
    };

    Ok(Some(InstalledApp {
        name,
        bundle_id: target,
        kind: "desktop".to_owned(),
        launch_path,
        last_used,
    }))
}

/// COM-call into IShellLinkW / IPersistFile to read the target `.exe` path and
/// any commandline arguments encoded in the shortcut. Returns `(target, args)`
/// — `args` is the empty string when the shortcut carries no arguments.
unsafe fn read_lnk_target(lnk_path: &Path) -> windows::core::Result<(String, String)> {
    let shell_link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
    let persist: IPersistFile = shell_link.cast()?;

    let wide_path = to_wide_nul(lnk_path.to_string_lossy().as_ref());
    persist.Load(PCWSTR(wide_path.as_ptr()), STGM(0))?;

    let mut path_buf = vec![0u16; MAX_PATH as usize + 1];
    // Raw shortcut paths can contain %windir%; launch_path consumers need the resolved target.
    shell_link.GetPath(&mut path_buf, std::ptr::null_mut(), 0)?;

    // INFOTIPSIZE (1024) is the documented upper bound for the LNK
    // arguments field; allocate one extra slot for the NUL terminator.
    let mut args_buf = vec![0u16; 1025];
    // GetArguments succeeds with an empty string when no args are set —
    // we don't need to special-case that case.
    let args_res = shell_link.GetArguments(&mut args_buf);
    let args = if args_res.is_ok() {
        decode_wstr(&args_buf)
    } else {
        String::new()
    };

    Ok((decode_wstr(&path_buf), args))
}

fn to_wide_nul(s: &str) -> Vec<u16> {
    let mut v: Vec<u16> = s.encode_utf16().collect();
    v.push(0);
    v
}

fn decode_wstr(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

// ── UWP / packaged-app enumeration via WinRT PackageManager ──────────────────

const UWP_SCAN_TIMEOUT: Duration = Duration::from_secs(4);
const UWP_SCAN_RECOVERY_COOLDOWN: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UwpScanDeadlineError {
    Timeout,
    Busy,
    Unavailable,
}

/// Process-wide bound for the optional WinRT package scan.
///
/// PackageManager calls cannot be safely cancelled after they enter WinRT. A
/// timed-out worker therefore retains this gate until it actually returns;
/// retries fail fast instead of accumulating one blocked thread per
/// `list_apps` call. Once a late worker returns, a short cooldown prevents a
/// hot retry loop against a broken package repository or token context.
fn uwp_scan_single_flight() -> &'static Arc<SingleFlight> {
    static GATE: OnceLock<Arc<SingleFlight>> = OnceLock::new();
    GATE.get_or_init(|| Arc::new(SingleFlight::new(UWP_SCAN_RECOVERY_COOLDOWN)))
}

fn run_uwp_scan<T, F>(
    gate: &Arc<SingleFlight>,
    timeout: Duration,
    f: F,
) -> Result<T, UwpScanDeadlineError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let Some(permit) = gate.try_acquire() else {
        return Err(UwpScanDeadlineError::Busy);
    };
    let deadline = permit.deadline();

    let (tx, rx) = mpsc::channel();
    let spawn = thread::Builder::new()
        .name("cua-uwp-package-scan".to_owned())
        .spawn(move || {
            let _ = tx.send(f());
            if permit.timed_out() {
                tracing::warn!(
                    target: "installed_apps",
                    "scan_uwp_packages: timed-out WinRT query returned; cooling down before retry"
                );
            }
            // Dropping the permit arms the cooldown after a timeout and
            // reopens the gate.
            drop(permit);
        });

    if let Err(error) = spawn {
        // The unspawned closure, and with it the permit, is already dropped,
        // which reopened the gate.
        tracing::warn!(
            target: "installed_apps",
            "scan_uwp_packages: failed to start bounded WinRT worker: {error}"
        );
        return Err(UwpScanDeadlineError::Unavailable);
    }

    match rx.recv_timeout(timeout) {
        Ok(result) => Ok(result),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // Starts the cooldown even when the worker returned in the
            // narrow interval after `recv_timeout` expired, so that race
            // cannot immediately launch another package query.
            deadline.expire();
            tracing::warn!(
                target: "installed_apps",
                "scan_uwp_packages: current-user WinRT query exceeded {}ms; returning Start Menu apps without UWP results. No additional package worker will start until this query returns",
                timeout.as_millis()
            );
            Err(UwpScanDeadlineError::Timeout)
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            tracing::warn!(
                target: "installed_apps",
                "scan_uwp_packages: bounded WinRT worker exited without a result"
            );
            Err(UwpScanDeadlineError::Unavailable)
        }
    }
}

fn scan_uwp_packages() -> Vec<InstalledApp> {
    match run_uwp_scan(
        uwp_scan_single_flight(),
        UWP_SCAN_TIMEOUT,
        scan_uwp_packages_unbounded,
    ) {
        Ok(packages) => packages,
        Err(UwpScanDeadlineError::Busy) => {
            tracing::debug!(
                target: "installed_apps",
                "scan_uwp_packages: skipped while a prior WinRT query is in flight or cooling down"
            );
            Vec::new()
        }
        Err(UwpScanDeadlineError::Timeout | UwpScanDeadlineError::Unavailable) => Vec::new(),
    }
}

/// One state of an installed package. The full name carries the version. The
/// folder and its files catch a developer package that changed under the same
/// version.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PackageStamp {
    folder: PathBuf,
    manifest: FileStamp,
    resources: Option<FileStamp>,
    names: NameSources,
}

/// What `Package.DisplayName` depends on outside the package: the user's
/// languages, and which packages are registered, because a language can come
/// in a resource package of its own.
#[derive(Clone, Debug, PartialEq, Eq)]
struct NameSources {
    languages: Vec<String>,
    registered: u64,
}

impl NameSources {
    /// `None` when either cannot be read; then nothing is reused.
    fn read() -> Option<Self> {
        let languages = windows::System::UserProfile::GlobalizationPreferences::Languages().ok()?;
        Some(Self {
            languages: languages.into_iter().map(|tag| tag.to_string()).collect(),
            registered: package_registration_time()?,
        })
    }
}

/// When the current user's package repository last gained or lost an entry.
fn package_registration_time() -> Option<u64> {
    use windows::core::w;
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryInfoKeyW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE,
    };
    let mut key = HKEY::default();
    let mut written = FILETIME::default();
    // SAFETY: the key is closed once, after its only use.
    unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!(r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages"),
            None,
            KEY_QUERY_VALUE,
            &mut key,
        )
        .ok()
        .ok()?;
        let queried = RegQueryInfoKeyW(
            key,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(&mut written),
        );
        let _ = RegCloseKey(key);
        queried.ok().ok()?;
    }
    Some(u64::from(written.dwHighDateTime) << 32 | u64::from(written.dwLowDateTime))
}

/// What reading a package's resources and manifest yields.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PackageDetails {
    display: String,
    app_id: String,
}

fn scan_uwp_packages_unbounded() -> Vec<InstalledApp> {
    static PACKAGES: OnceLock<ScanCache<String, PackageStamp, PackageDetails>> = OnceLock::new();
    let cache = PACKAGES.get_or_init(|| ScanCache(Mutex::default()));
    let known = cache.load();
    // Wrapped in catch_unwind because the WinRT activation path can panic on
    // very old Windows builds (pre-1809) that lack PackageManager altogether.
    let result = std::panic::catch_unwind(|| -> windows::core::Result<Vec<InstalledApp>> {
        use windows::Management::Deployment::{PackageManager, PackageTypes};

        let pm = PackageManager::new()?;
        // The no-user overload queries the machine package repository and can
        // require privileges a normal per-user daemon does not have. Microsoft
        // documents an empty SID here as the current user, which matches both
        // list_apps semantics and Get-AppxPackage's default scope.
        let packages = pm.FindPackagesByUserSecurityIdWithPackageTypes(
            &windows::core::HSTRING::new(),
            PackageTypes::Main,
        )?;

        let packages: Vec<Package> = packages.into_iter().collect();
        let names = NameSources::read();
        let read = read_in_parts(&packages, |part| {
            part.iter()
                .filter_map(|pkg| read_package(pkg, &known, names.as_ref()))
                .collect()
        });
        let mut out = Vec::with_capacity(read.len());
        let mut found = HashMap::with_capacity(read.len());
        for (app, entry) in read {
            out.extend(app);
            found.extend(entry);
        }
        cache.store(found);
        Ok(out)
    });

    match result {
        Ok(Ok(v)) => {
            // #1636: when scan_uwp_packages returns 0 packages, log a warning
            // so users hitting the "Calculator isn't in list_apps" gap see a
            // hint immediately instead of silently empty output. The Windows
            // packaging stack reliably has Microsoft.WindowsCalculator and
            // similar OS-bundled UWP apps registered for every user that's
            // logged in interactively at least once, so a zero result usually
            // means PackageManager.FindPackagesByUserSecurityIdWithPackageTypes failed
            // silently (rare COM hiccup, locale issue, etc.) rather than a
            // truly empty package set. Surfacing this in tracing lets users
            // and triage agents (#1636) diagnose without an extra Win32 round-
            // trip. Set RUST_LOG=installed_apps=warn to see the message.
            if v.is_empty() {
                tracing::warn!(
                    target: "installed_apps",
                    "scan_uwp_packages: WinRT PackageManager.FindPackagesByUserSecurityIdWithPackageTypes(current user, Main) \
                     returned 0 UWP packages. Expected at least the OS-bundled apps \
                     (Calculator, modern Settings, Photos, ...). See #1636 — usually means \
                     either a COM activation hiccup or a per-user package context the daemon \
                     can't see. Cross-check with PowerShell `Get-AppxPackage`."
                );
            }
            v
        }
        Ok(Err(e)) => {
            tracing::warn!(target: "installed_apps", "scan_uwp_packages: WinRT error: {e}");
            Vec::new()
        }
        Err(_) => {
            tracing::warn!(target: "installed_apps", "scan_uwp_packages: panicked (very old Windows?)");
            Vec::new()
        }
    }
}

type Packages = HashMap<String, (PackageStamp, PackageDetails)>;
type PackageEntry = (String, (PackageStamp, PackageDetails));

/// The app of one package, `None` for a system part, and what the next scan
/// may reuse of it. `None` when the package has no usable identity.
fn read_package(
    pkg: &Package,
    known: &Packages,
    names: Option<&NameSources>,
) -> Option<(Option<InstalledApp>, Option<PackageEntry>)> {
    let id = pkg.Id().ok()?;
    let family_name = id.FamilyName().ok()?.to_string();
    if family_name.is_empty() {
        return None;
    }

    // (Frameworks: Visual C++ runtime, .NET shared assemblies,
    // language packs etc.) We'd ideally filter via
    // `pkg.IsFramework()`, but that WinRT call has been observed
    // to hang in Session 0 on some Win11 SKUs. Skipping for now;
    // the opaque-family-name filter below catches most of the
    // noise these would have contributed.

    let folder = pkg
        .InstalledPath()
        .map(|path| path.to_string())
        .ok()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    let stamp = folder.as_ref().zip(names).and_then(|(folder, names)| {
        let stamp = |file| FileStamp::of(&std::fs::metadata(folder.join(file)).ok()?);
        Some(PackageStamp {
            folder: folder.clone(),
            manifest: stamp(MANIFEST)?,
            resources: stamp("resources.pri"),
            names: names.clone(),
        })
    });
    let source = id.FullName().ok().map(|name| name.to_string()).zip(stamp);
    let (details, keep) = match source
        .as_ref()
        .and_then(|(name, stamp)| cached(known, name, stamp))
    {
        Some(details) => (details, true),
        None => {
            let raw_display = pkg.DisplayName().ok().map(|name| name.to_string());
            let manifest = folder
                .as_ref()
                .and_then(|folder| std::fs::read_to_string(folder.join(MANIFEST)).ok());
            // A name that is missing or not resolved yet falls back below,
            // as an unreadable manifest does, and is read again next time.
            let named = raw_display
                .as_deref()
                .map(str::trim)
                .is_some_and(|name| !name.is_empty() && !name.starts_with("ms-resource:"));
            let complete = named && manifest.is_some();
            let details = package_details(raw_display, manifest.as_deref(), &family_name);
            (details, complete)
        }
    };
    let entry = source
        .filter(|_| keep)
        .map(|(name, stamp)| (name, (stamp, details.clone())));
    let PackageDetails { display, app_id } = details;

    // Filter out packages whose display name ended up identical
    // to the family name (e.g. `1527c705-839a-4832-...!App` for
    // an opaque system Component without a `<Properties><DisplayName>`
    // entry in its manifest). These show up as line noise in
    // list_apps and are typically unactivatable system pieces
    // the agent should never invoke. Real user-facing apps
    // almost always have a meaningful DisplayName.
    if display == family_name && looks_like_opaque_system_family(&family_name) {
        return Some((None, entry));
    }
    let app = InstalledApp {
        name: display,
        launch_path: format!("shell:appsFolder\\{family_name}!{app_id}"),
        bundle_id: family_name,
        kind: "uwp".to_owned(),
        last_used: folder.as_deref().and_then(read_install_mtime),
    };
    Some((Some(app), entry))
}

const MANIFEST: &str = "AppxManifest.xml";

/// The display name and `Application.Id` of a package. Without a manifest Id,
/// "App" keeps compatibility with single-entry packages.
fn package_details(
    raw_display: Option<String>,
    manifest: Option<&str>,
    family_name: &str,
) -> PackageDetails {
    PackageDetails {
        display: normalize_uwp_display_name(raw_display, manifest, family_name),
        app_id: manifest
            .and_then(first_application_id)
            .unwrap_or_else(|| "App".to_owned()),
    }
}

/// The `Id` of the first `<Application>` element in an AppxManifest. The
/// enclosing `<Applications>` element shares the prefix and has no `Id`, so
/// the tag name must end where the prefix does. Comments, CDATA, processing
/// instructions and declarations are skipped, since only they can hold a `<`
/// that does not start a tag. Attributes are read in XML syntax: whitespace
/// around `=`, and either quote.
fn first_application_id(xml: &str) -> Option<String> {
    const TAG: &str = "<Application";
    let mut rest = xml;
    loop {
        rest = &rest[rest.find('<')?..];
        let skip_to = [
            ("<!--", "-->"),
            ("<![CDATA[", "]]>"),
            ("<?", "?>"),
            ("<!", ">"),
        ]
        .into_iter()
        .find(|(open, _)| rest.starts_with(open));
        if let Some((open, close)) = skip_to {
            let body = &rest[open.len()..];
            rest = &body[body.find(close)? + close.len()..];
            continue;
        }
        if let Some(after) = rest.strip_prefix(TAG) {
            if after.starts_with(|c: char| c.is_whitespace() || c == '>' || c == '/') {
                rest = after;
                break;
            }
        }
        rest = &rest[1..];
    }
    loop {
        rest = rest.trim_start();
        if rest.is_empty() || rest.starts_with(['>', '/']) {
            return None;
        }
        let name_end = rest.find(|c: char| c.is_whitespace() || c == '=')?;
        let name = &rest[..name_end];
        rest = rest[name_end..]
            .trim_start()
            .strip_prefix('=')?
            .trim_start();
        let quote = rest.chars().next().filter(|c| *c == '"' || *c == '\'')?;
        rest = &rest[1..];
        let value_end = rest.find(quote)?;
        if name == "Id" {
            let id = rest[..value_end].trim();
            return (!id.is_empty()).then(|| id.to_owned());
        }
        rest = &rest[value_end + 1..];
    }
}

fn normalize_uwp_display_name(
    raw_display: Option<String>,
    manifest: Option<&str>,
    family_name: &str,
) -> String {
    let trimmed = raw_display
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");

    if trimmed.is_empty() {
        return family_name.to_owned();
    }
    // Many packaged apps expose an unresolved "ms-resource:" token via
    // Package.DisplayName(). When that happens, prefer manifest
    // Properties/DisplayName if it is a concrete user-facing string.
    if trimmed.starts_with("ms-resource:") {
        if let Some(manifest_name) = manifest.and_then(manifest_display_name) {
            return manifest_name;
        }
    }
    trimmed.to_owned()
}

/// True when a UWP family name looks like an opaque system component
/// rather than a real user-facing app — GUID-prefixed packages
/// (`{8-4-4-4-12}_pubid`) or names that begin with `Windows.Internal`.
///
/// These packages routinely ship without a meaningful `DisplayName` /
/// `Properties/DisplayName` (e.g. `CredentialDialogHost`,
/// `CloudExperienceHost`, internal language shims), so they fall through
/// `normalize_uwp_display_name`'s fallbacks to the family name itself.
/// Reporting that in `list_apps` is just noise — agents can't usefully
/// launch them and they crowd out actual installed apps.
fn looks_like_opaque_system_family(family_name: &str) -> bool {
    // Strip the publisher suffix (`_pubid`) before testing the
    // package-name half — that's where the GUID lives.
    let pkg_name = family_name.split('_').next().unwrap_or(family_name);

    // `Windows.Internal.*` is Microsoft's own conventional namespace
    // for internal-only packages.
    if pkg_name.starts_with("Windows.Internal") {
        return true;
    }

    // GUID pattern: 8-4-4-4-12 hex with `-` separators.
    let mut parts = pkg_name.splitn(5, '-');
    let segs = [
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
    ];
    let expected_lens = [8, 4, 4, 4, 12];
    let all_hex = segs
        .iter()
        .zip(expected_lens.iter())
        .all(|(s, &n)| s.len() == n && s.chars().all(|c| c.is_ascii_hexdigit()));
    all_hex
}

/// Best-effort parse of AppxManifest.xml to extract `<Properties><DisplayName>`.
fn manifest_display_name(xml: &str) -> Option<String> {
    let key = "<DisplayName>";
    let start = xml.find(key)? + key.len();
    let rest = &xml[start..];
    let end = rest.find("</DisplayName>")?;
    let value = rest[..end].trim();
    if value.is_empty() || value.starts_with("ms-resource:") {
        None
    } else {
        Some(value.to_owned())
    }
}
/// Resolve a UWP package's install-path mtime to an RFC3339 string.
fn read_install_mtime(folder: &Path) -> Option<String> {
    let meta = std::fs::metadata(folder).ok()?;
    let modified = meta.modified().ok()?;
    let duration = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    cua_driver_core::timestamp::unix_secs_to_rfc3339(duration.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    fn app(name: &str) -> InstalledApp {
        InstalledApp {
            name: name.to_owned(),
            bundle_id: format!(r"C:\Apps\{name}.exe"),
            kind: "desktop".to_owned(),
            launch_path: format!(r"C:\Apps\{name}.exe"),
            last_used: None,
        }
    }

    /// A shortcut is read once per state of its file. The marker entries
    /// stand in for a first read, so a hit is visible as the marker.
    #[test]
    fn a_shortcut_is_reused_only_while_its_file_is_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("Vendor");
        std::fs::create_dir(&folder).unwrap();
        let kept = folder.join("Kept.lnk");
        let changed = folder.join("Changed.lnk");
        let removed = folder.join("Removed.LNK");
        for path in [&kept, &changed, &removed, &folder.join("Readme.txt")] {
            std::fs::write(path, "not a shell link").unwrap();
        }
        let roots = [root.path().to_path_buf()];
        let known: Shortcuts = [&kept, &changed, &removed]
            .into_iter()
            .map(|path| {
                let stamp = FileStamp::of(&std::fs::metadata(path).unwrap()).unwrap();
                let name = path.file_stem().unwrap().to_str().unwrap();
                (path.clone(), (stamp, Some(app(name))))
            })
            .collect();
        let names = |apps: &[InstalledApp]| {
            let mut names: Vec<String> = apps.iter().map(|app| app.name.clone()).collect();
            names.sort();
            names
        };
        let (apps, found) = scan_shortcuts(&roots, &known);
        assert_eq!(names(&apps), ["Changed", "Kept", "Removed"]);
        assert_eq!(found.len(), 3, "only shortcuts are remembered");

        std::fs::write(&changed, "rewritten, and longer than before").unwrap();
        std::fs::remove_file(&removed).unwrap();
        let (apps, found) = scan_shortcuts(&roots, &found);
        assert_eq!(
            names(&apps),
            ["Kept"],
            "the rewritten file is no shell link"
        );
        assert_eq!(
            found.keys().collect::<Vec<_>>(),
            [&kept],
            "failures and gone files leave"
        );

        let (apps, found) = scan_shortcuts(&roots, &Shortcuts::new());
        assert!(
            apps.is_empty() && found.is_empty(),
            "nothing known, nothing readable"
        );
    }

    #[test]
    fn package_details_fall_back_as_the_manifest_allows() {
        let manifest = "<Package><Properties><DisplayName>Notes</DisplayName></Properties>\
            <Applications><Application Id=\"Main\"/></Applications></Package>";
        let read = |raw: Option<&str>, manifest| {
            let details = package_details(raw.map(str::to_owned), manifest, "Fam_1");
            (details.display, details.app_id)
        };
        let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        assert_eq!(
            read(Some(" Notizen "), Some(manifest)),
            pair("Notizen", "Main")
        );
        assert_eq!(
            read(Some("ms-resource:Name"), Some(manifest)),
            pair("Notes", "Main")
        );
        assert_eq!(
            read(Some("ms-resource:Name"), None),
            pair("ms-resource:Name", "App")
        );
        assert_eq!(read(None, Some(manifest)), pair("Fam_1", "Main"));
        assert_eq!(read(None, None), pair("Fam_1", "App"));
    }

    #[test]
    fn first_application_id_skips_the_applications_wrapper() {
        let manifest = r#"<Package><Applications>
            <Application uap10:HostId="Host" Id="Editor" Executable="editor.exe" EntryPoint="Windows.FullTrustApplication">
            </Application>
            <Application Id="Viewer" Executable="viewer.exe"/>
        </Applications></Package>"#;
        assert_eq!(first_application_id(manifest).as_deref(), Some("Editor"));
    }

    #[test]
    fn first_application_id_skips_markup_that_is_not_a_tag() {
        let manifest = r#"<?xml version="1.0"?><Package><Applications>
            <!-- <Application Id="OldEditor"/> -->
            <![CDATA[<Application Id="Data"/>]]>
            <?pi <Application Id="Instruction"/> ?>
            <Application Id="Editor"/>
        </Applications></Package>"#;
        assert_eq!(first_application_id(manifest).as_deref(), Some("Editor"));
    }

    #[test]
    fn first_application_id_reads_any_xml_attribute_spelling() {
        let manifest = "<Applications><Application Name='a>b' Id = 'Editor'/></Applications>";
        assert_eq!(first_application_id(manifest).as_deref(), Some("Editor"));
    }

    #[test]
    fn first_application_id_is_none_without_an_application_element() {
        assert_eq!(
            first_application_id("<Package><Applications/></Package>"),
            None
        );
    }

    #[test]
    fn shortcut_environment_target_resolves_without_changing_arguments() {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
            .ok()
            .expect("initialize COM for shortcut resolution");
        struct Apartment;
        impl Drop for Apartment {
            fn drop(&mut self) {
                unsafe { CoUninitialize() };
            }
        }
        let _apartment = Apartment;
        let directory = tempfile::tempdir().expect("create shortcut fixture directory");
        let link_path = directory.path().join("Environment target.lnk");
        let link_path_wide = to_wide_nul(link_path.to_str().expect("fixture path is UTF-8"));
        let target = to_wide_nul(r"%windir%\system32\cmd.exe");
        let expected = PathBuf::from(std::env::var_os("windir").expect("Windows directory"))
            .join("system32")
            .join("cmd.exe")
            .canonicalize()
            .expect("Windows command processor exists");

        for arguments in ["", r#"/d /c echo "argument with spaces""#] {
            let link: IShellLinkW = unsafe {
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).expect("create shell link")
            };
            let arguments_wide = to_wide_nul(arguments);
            let persist: IPersistFile = link.cast().expect("shell link persistence");
            unsafe {
                link.SetPath(PCWSTR(target.as_ptr()))
                    .expect("set environment target");
                link.SetArguments(PCWSTR(arguments_wide.as_ptr()))
                    .expect("set arguments");
                persist
                    .Save(PCWSTR(link_path_wide.as_ptr()), true)
                    .expect("save shortcut");
                let mut raw = vec![0u16; MAX_PATH as usize + 1];
                link.GetPath(
                    &mut raw,
                    std::ptr::null_mut(),
                    windows::Win32::UI::Shell::SLGP_RAWPATH.0 as u32,
                )
                .expect("inspect raw target");
                assert!(
                    decode_wstr(&raw).starts_with('%'),
                    "fixture must preserve its environment token"
                );
            }

            let app = resolve_lnk(&link_path)
                .expect("read environment shortcut")
                .expect("discover environment shortcut");
            assert_eq!(
                PathBuf::from(&app.bundle_id)
                    .canonicalize()
                    .expect("resolved executable exists"),
                expected
            );
            assert!(!app.launch_path.contains("%windir%"));
            if !arguments.is_empty() {
                assert!(app.launch_path.ends_with(&format!(" {arguments}")));
            }
        }
    }

    #[test]
    fn wedged_uwp_scan_has_bounded_worker_growth_and_recovers() {
        let gate = Arc::new(SingleFlight::new(Duration::from_millis(500)));
        let starts = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let starts_for_worker = Arc::clone(&starts);
        let active_for_worker = Arc::clone(&active);
        let max_active_for_worker = Arc::clone(&max_active);
        let first = run_uwp_scan(&gate, Duration::from_millis(20), move || {
            starts_for_worker.fetch_add(1, Ordering::SeqCst);
            let now_active = active_for_worker.fetch_add(1, Ordering::SeqCst) + 1;
            max_active_for_worker.fetch_max(now_active, Ordering::SeqCst);
            started_tx
                .send(())
                .expect("test should observe worker start");
            release_rx.recv().expect("test should release worker");
            active_for_worker.fetch_sub(1, Ordering::SeqCst);
            7
        });

        assert_eq!(first, Err(UwpScanDeadlineError::Timeout));
        started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("worker should have started");

        for _ in 0..100 {
            assert_eq!(
                run_uwp_scan(&gate, Duration::from_millis(20), || 99),
                Err(UwpScanDeadlineError::Busy)
            );
        }
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert_eq!(max_active.load(Ordering::SeqCst), 1);

        release_tx
            .send(())
            .expect("worker should still be listening");
        let wait_deadline = Instant::now() + Duration::from_secs(1);
        while gate.is_in_flight() && Instant::now() < wait_deadline {
            thread::yield_now();
        }
        assert!(!gate.is_in_flight());
        assert_eq!(
            run_uwp_scan(&gate, Duration::from_millis(20), || 99),
            Err(UwpScanDeadlineError::Busy),
            "a late return should enter cooldown"
        );

        thread::sleep(Duration::from_millis(600));
        assert_eq!(run_uwp_scan(&gate, Duration::from_secs(1), || 42), Ok(42));
        assert_eq!(max_active.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn opaque_system_family_matches_guid_prefix() {
        // Both real-world examples seen on a stock Win11 image where
        // Package.DisplayName resolved to an unresolved ms-resource:
        // token and AppxManifest.xml didn't have a Properties/DisplayName.
        assert!(looks_like_opaque_system_family(
            "1527c705-839a-4832-9118-54d4Bd6a0c89_cw5n1h2txyewy"
        ));
        assert!(looks_like_opaque_system_family(
            "F46D4000-FD22-4DB4-AC8E-4E1DDDE828FE_cw5n1h2txyewy"
        ));
    }

    #[test]
    fn opaque_system_family_matches_internal_namespace() {
        assert!(looks_like_opaque_system_family(
            "Windows.Internal.ShellExperience_cw5n1h2txyewy"
        ));
        assert!(looks_like_opaque_system_family(
            "Windows.Internal.PrintingFramework_cw5n1h2txyewy"
        ));
    }

    #[test]
    fn opaque_system_family_keeps_real_apps() {
        // Familiar packaged apps must NOT be filtered out — their family
        // names don't look like GUIDs and don't start with the internal
        // prefix.
        assert!(!looks_like_opaque_system_family(
            "Microsoft.WindowsNotepad_8wekyb3d8bbwe"
        ));
        assert!(!looks_like_opaque_system_family(
            "Microsoft.WindowsCalculator_8wekyb3d8bbwe"
        ));
        assert!(!looks_like_opaque_system_family(
            "Microsoft.MicrosoftEdge.Stable_8wekyb3d8bbwe"
        ));
        assert!(!looks_like_opaque_system_family(
            "SpotifyAB.SpotifyMusic_zpdnekdrzrea0"
        ));
    }

    #[test]
    fn opaque_system_family_handles_missing_publisher_suffix() {
        // No underscore = no publisher half. Still examine the whole
        // string for the GUID / internal-namespace shape.
        assert!(looks_like_opaque_system_family(
            "1527c705-839a-4832-9118-54d4Bd6a0c89"
        ));
        assert!(!looks_like_opaque_system_family("Microsoft.WindowsNotepad"));
        assert!(!looks_like_opaque_system_family(""));
    }
}
