use crate::{
    config::{VERSION, wide_path},
    http::Session,
};
use serde_json::Value;
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    process::{Child, Command},
    ptr, thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0},
    Security::Cryptography::{
        BCRYPT_SHA256_ALGORITHM, BCryptCloseAlgorithmProvider, BCryptHash,
        BCryptOpenAlgorithmProvider,
    },
    Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, ReplaceFileW, SYNCHRONIZE,
    },
    System::Threading::{OpenProcess, WaitForSingleObject},
};

const REPOSITORY: &str = "MercyByDegrees/RetroPresence";
const EXE_NAME: &str = "RetroPresence.exe";
const MAX_RELEASE_METADATA: usize = 512 * 1024;
const MAX_EXE: usize = 16 * 1024 * 1024;
const STAGING_PREFIX: &str = ".retropresence-update-";
const HELPER_NAME: &str = "updater.exe";
const CANDIDATE_NAME: &str = "candidate.exe";
const BACKUP_NAME: &str = "previous.exe";
const READY_NAME: &str = "started";

#[derive(Debug)]
pub struct Release {
    pub tag: String,
    digest: String,
    size: usize,
}

pub enum Check {
    Available(Release),
    Current,
    Unpublished,
}

pub fn check() -> io::Result<Check> {
    let session = Session::new()?;
    let response = session.get(
        "api.github.com",
        &format!("/repos/{REPOSITORY}/releases/latest"),
        "Accept: application/vnd.github+json\r\n",
    )?;
    match response.status {
        200 => select_release(&response.body(MAX_RELEASE_METADATA)?, VERSION),
        404 => Ok(Check::Unpublished),
        status => Err(io::Error::other(format!("GitHub returned HTTP {status}."))),
    }
}

fn version(tag: &str) -> Option<[u64; 3]> {
    let mut numbers = tag.strip_prefix('v').unwrap_or(tag).split('.');
    let parts = [
        numbers.next()?.parse().ok()?,
        numbers.next()?.parse().ok()?,
        numbers.next()?.parse().ok()?,
    ];
    numbers.next().is_none().then_some(parts)
}

fn digest_is_valid(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn select_release(body: &[u8], current: &str) -> io::Result<Check> {
    let release: Value = serde_json::from_slice(body).map_err(io::Error::other)?;
    if release["draft"] != false || release["prerelease"] != false {
        return Err(io::Error::other("GitHub did not return a stable release."));
    }
    let tag = release["tag_name"]
        .as_str()
        .filter(|tag| tag.starts_with('v'))
        .ok_or_else(|| io::Error::other("The release is missing a version tag."))?;
    let candidate =
        version(tag).ok_or_else(|| io::Error::other("The release version is invalid."))?;
    if candidate <= version(current).expect("numeric build version") {
        return Ok(Check::Current);
    }
    let asset = release["assets"]
        .as_array()
        .and_then(|assets| {
            assets
                .iter()
                .find(|asset| asset["name"] == EXE_NAME && asset["state"] == "uploaded")
        })
        .ok_or_else(|| io::Error::other("The stable release has no Windows executable."))?;
    let digest = asset["digest"]
        .as_str()
        .and_then(|value| value.strip_prefix("sha256:"))
        .filter(|value| digest_is_valid(value))
        .ok_or_else(|| {
            io::Error::other("GitHub did not provide a SHA-256 checksum for the executable.")
        })?;
    let size = asset["size"]
        .as_u64()
        .filter(|size| (1..=MAX_EXE as u64).contains(size))
        .ok_or_else(|| io::Error::other("The update executable size is invalid."))?
        as usize;
    Ok(Check::Available(Release {
        tag: tag.into(),
        digest: digest.to_ascii_lowercase(),
        size,
    }))
}

fn download(session: &Session, release: &Release) -> io::Result<Vec<u8>> {
    let mut host = "github.com".to_owned();
    let mut path = format!("/{REPOSITORY}/releases/download/{}/{EXE_NAME}", release.tag);
    for _ in 0..4 {
        let response = session.get(&host, &path, "")?;
        match response.status {
            200 => {
                let bytes = response.body(release.size)?;
                if bytes.len() != release.size || sha256(&bytes)? != release.digest {
                    return Err(io::Error::other(
                        "The download does not match GitHub’s checksum.",
                    ));
                }
                return Ok(bytes);
            }
            301 | 302 | 303 | 307 | 308 => {
                let location = response.location()?;
                let (next_host, next_path) = asset_location(&location)?;
                host = next_host.to_owned();
                path = next_path.to_owned();
            }
            status => {
                return Err(io::Error::other(format!(
                    "GitHub download returned HTTP {status}."
                )));
            }
        }
    }
    Err(io::Error::other(
        "GitHub redirected the download too many times.",
    ))
}

fn asset_location(url: &str) -> io::Result<(&str, &str)> {
    if let Some(rest) = url.strip_prefix("https://")
        && let Some(separator) = rest.find('/')
        && url
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'\\' | b'#'))
    {
        let (host, path) = rest.split_at(separator);
        if matches!(
            host,
            "release-assets.githubusercontent.com" | "objects.githubusercontent.com"
        ) {
            return Ok((host, path));
        }
    }
    Err(io::Error::other(
        "GitHub redirected the download to an unexpected location.",
    ))
}

fn sha256(bytes: &[u8]) -> io::Result<String> {
    let mut provider = ptr::null_mut();
    let mut digest = [0u8; 32];
    unsafe {
        let open =
            BCryptOpenAlgorithmProvider(&mut provider, BCRYPT_SHA256_ALGORITHM, ptr::null(), 0);
        if open < 0 {
            return Err(io::Error::other("Windows could not start SHA-256."));
        }
        let hash = BCryptHash(
            provider,
            ptr::null(),
            0,
            bytes.as_ptr(),
            bytes.len() as u32,
            digest.as_mut_ptr(),
            digest.len() as u32,
        );
        BCryptCloseAlgorithmProvider(provider, 0);
        if hash < 0 {
            return Err(io::Error::other("Windows could not compute SHA-256."));
        }
    }
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn read_exe(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take((MAX_EXE + 1) as u64)
        .read_to_end(&mut bytes)?;
    if is_windows_x64(&bytes) {
        Ok(bytes)
    } else {
        Err(io::Error::other(
            "The update is not a valid Windows x64 executable.",
        ))
    }
}

fn is_windows_x64(bytes: &[u8]) -> bool {
    if !bytes.starts_with(b"MZ") || !(64..=MAX_EXE).contains(&bytes.len()) {
        return false;
    }
    let offset = u32::from_le_bytes(bytes[60..64].try_into().unwrap()) as usize;
    bytes.get(offset..offset + 6) == Some(b"PE\0\0\x64\x86")
}

pub struct Staged {
    folder: PathBuf,
    executable_name: OsString,
    digest: String,
}

pub fn prepare(release: &Release) -> io::Result<Staged> {
    let exe = env::current_exe()?;
    let parent = exe
        .parent()
        .ok_or_else(|| io::Error::other("The app folder could not be found."))?;
    let bytes = download(&Session::new()?, release)?;
    if !is_windows_x64(&bytes) {
        return Err(io::Error::other(
            "The download is not a Windows x64 executable.",
        ));
    }
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let portable = parent.join("portable-data");
    fs::create_dir_all(&portable)?;
    let folder = portable.join(format!("{STAGING_PREFIX}{}-{nonce}", std::process::id()));
    fs::create_dir(&folder)?;
    let staged = (|| {
        let mut candidate = File::create_new(folder.join(CANDIDATE_NAME))?;
        candidate.write_all(&bytes)?;
        candidate.sync_all()?;
        fs::copy(&exe, folder.join(HELPER_NAME))?;
        Ok(Staged {
            folder: folder.clone(),
            executable_name: exe.file_name().unwrap().to_owned(),
            digest: release.digest.clone(),
        })
    })();
    if staged.is_err() {
        clean(&folder);
    }
    staged
}

impl Staged {
    pub fn launch(self, tray: bool) -> io::Result<()> {
        let mut helper = Command::new(self.folder.join(HELPER_NAME));
        helper
            .arg("--apply-update")
            .arg(std::process::id().to_string())
            .arg(self.executable_name)
            .arg(self.digest);
        if tray {
            helper.arg("--tray");
        }
        if let Err(err) = helper.spawn() {
            clean(&self.folder);
            return Err(err);
        }
        Ok(())
    }
}

fn single_component(value: &OsStr) -> bool {
    let mut components = Path::new(value).components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(_)), None)
    ) && Path::new(value).file_name() == Some(value)
}

fn staging_name(value: &OsStr) -> bool {
    single_component(value)
        && value.to_str().is_some_and(|name| {
            name.strip_prefix(STAGING_PREFIX)
                .and_then(|parts| parts.split_once('-'))
                .is_some_and(|(pid, nonce)| {
                    pid.parse::<u32>().is_ok() && nonce.parse::<u128>().is_ok()
                })
        })
}

fn app_folder(staging: &Path) -> Option<&Path> {
    let parent = staging.parent()?;
    if staging_name(staging.file_name()?) && parent.file_name()? == "portable-data" {
        parent.parent()
    } else {
        None
    }
}

pub fn apply_from_args() -> io::Result<()> {
    let mut args = env::args_os().skip(2);
    let pid = args
        .next()
        .and_then(|arg| arg.to_str()?.parse::<u32>().ok())
        .filter(|pid| *pid != 0);
    let Some((pid, name, digest)) = pid
        .zip(args.next())
        .zip(args.next())
        .map(|((pid, name), digest)| (pid, name, digest))
    else {
        return Err(io::Error::other("Update arguments are incomplete."));
    };
    if !single_component(&name)
        || !Path::new(&name)
            .extension()
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case("exe"))
        || !digest.to_str().is_some_and(digest_is_valid)
    {
        return Err(io::Error::other("Update arguments are invalid."));
    }
    let helper = env::current_exe()?;
    let staging = helper
        .parent()
        .filter(|_| helper.file_name() == Some(OsStr::new(HELPER_NAME)))
        .ok_or_else(|| io::Error::other("The update helper is in the wrong location."))?;
    let folder =
        app_folder(staging).ok_or_else(|| io::Error::other("The update folder is invalid."))?;
    let tray = match args.next() {
        None => false,
        Some(arg) if arg == "--tray" && args.next().is_none() => true,
        _ => return Err(io::Error::other("Unexpected update argument.")),
    };
    let target = folder.join(name);
    wait_for_exit(pid, 30_000)?;
    let candidate = staging.join(CANDIDATE_NAME);
    let backup = staging.join(BACKUP_NAME);
    if sha256(&read_exe(&target)?)? != sha256(&read_exe(&helper)?)? {
        return Err(io::Error::other(
            "The installed app changed before the update could be applied.",
        ));
    }
    let expected_hash = digest.to_str().unwrap().to_ascii_lowercase();
    if !read_exe(&candidate)
        .and_then(|bytes| sha256(&bytes))
        .is_ok_and(|hash| hash == expected_hash)
    {
        let _ = restart(&target, staging, "--update-recovered", tray);
        return Err(io::Error::other(
            "The staged update no longer matches its checksum.",
        ));
    }
    if let Err(err) = replace(&target, &candidate, &backup) {
        if backup.exists() {
            restore(&target, &backup)?;
        }
        let _ = restart(&target, staging, "--update-recovered", tray);
        return Err(err);
    }
    if restart(&target, staging, "--update-complete", tray)
        .is_ok_and(|child| started(child, staging))
    {
        return Ok(());
    }
    restore(&target, &backup)?;
    restart(&target, staging, "--update-recovered", tray)?;
    Err(io::Error::other(
        "The updated app did not start. The previous version was restored.",
    ))
}

fn wait_for_exit(pid: u32, wait_ms: u32) -> io::Result<()> {
    unsafe {
        let handle = OpenProcess(SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                return Ok(());
            }
            return Err(error);
        }
        let result = WaitForSingleObject(handle, wait_ms);
        CloseHandle(handle);
        if result == WAIT_OBJECT_0 {
            Ok(())
        } else {
            Err(io::Error::other(
                "The previous RetroPresence process is still running.",
            ))
        }
    }
}

fn replace(target: &Path, candidate: &Path, backup: &Path) -> io::Result<()> {
    let result = unsafe {
        ReplaceFileW(
            wide_path(target).as_ptr(),
            wide_path(candidate).as_ptr(),
            wide_path(backup).as_ptr(),
            0,
            ptr::null(),
            ptr::null(),
        )
    };
    if result != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn restore(target: &Path, backup: &Path) -> io::Result<()> {
    let result = unsafe {
        MoveFileExW(
            wide_path(backup).as_ptr(),
            wide_path(target).as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if result != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn restart(target: &Path, staging: &Path, flag: &str, tray: bool) -> io::Result<Child> {
    let mut process = Command::new(target);
    process
        .arg(flag)
        .arg(staging.file_name().unwrap())
        .arg(std::process::id().to_string());
    if tray {
        process.arg("--tray");
    }
    process.spawn()
}

fn started(mut child: Child, staging: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if child.try_wait().ok().flatten().is_some() {
            return false;
        }
        if staging.join(READY_NAME).is_file() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

pub enum Startup {
    Normal,
    Updated,
    Recovered,
}

pub fn after_window_started() -> Startup {
    let mut args = env::args_os().skip(1);
    let status = match args.next().as_deref().and_then(OsStr::to_str) {
        Some("--update-complete") => Startup::Updated,
        Some("--update-recovered") => Startup::Recovered,
        _ => return Startup::Normal,
    };
    let Some(folder) = args.next().filter(|path| staging_name(path)) else {
        return Startup::Normal;
    };
    let Some(helper_pid) = args
        .next()
        .and_then(|arg| arg.to_str()?.parse::<u32>().ok())
    else {
        return Startup::Normal;
    };
    let staging = crate::config::data_dir().join(folder);
    if matches!(status, Startup::Updated) && File::create_new(staging.join(READY_NAME)).is_err() {
        return Startup::Normal;
    }
    thread::spawn(move || {
        if wait_for_exit(helper_pid, 30_000).is_ok() {
            clean(&staging);
        }
    });
    status
}

fn clean(staging: &Path) {
    for name in [CANDIDATE_NAME, BACKUP_NAME, HELPER_NAME, READY_NAME] {
        let _ = fs::remove_file(staging.join(name));
    }
    let _ = fs::remove_dir(staging);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_offers_newer_stable_versions_with_verified_windows_assets() {
        let mut release = json!({"draft":false,"prerelease":false,"tag_name":"v0.10.0",
            "assets":[{"name":EXE_NAME,"state":"uploaded","size":123,
                "digest":format!("sha256:{}", "a".repeat(64))}]});
        assert!(matches!(
            select_release(&release.to_string().into_bytes(), "0.9.0"),
            Ok(Check::Available(_))
        ));
        assert!(matches!(
            select_release(&release.to_string().into_bytes(), "0.10.1"),
            Ok(Check::Current)
        ));
        release["assets"][0]["digest"] = json!(null);
        assert!(select_release(&release.to_string().into_bytes(), "0.9.0").is_err());
        release["prerelease"] = json!(true);
        assert!(select_release(&release.to_string().into_bytes(), "0.9.0").is_err());
    }

    #[test]
    fn checks_checksum_and_rejects_other_redirect_hosts() {
        assert_eq!(
            sha256(b"abc").unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(
            asset_location("https://release-assets.githubusercontent.com/safe?download=1").is_ok()
        );
        assert!(asset_location("http://release-assets.githubusercontent.com/unsafe").is_err());
        assert!(
            asset_location("https://release-assets.githubusercontent.com.evil.invalid/unsafe")
                .is_err()
        );
        assert!(!staging_name(OsStr::new("..\\.retropresence-update-1-1")));
    }

    #[test]
    #[ignore = "downloads the public v0.2.1 Windows release from GitHub"]
    fn github_asset_download_smoke() {
        let session = Session::new().unwrap();
        let response = session
            .get(
                "api.github.com",
                &format!("/repos/{REPOSITORY}/releases/tags/v0.2.1"),
                "Accept: application/vnd.github+json\r\n",
            )
            .unwrap();
        assert_eq!(response.status, 200);
        let mut metadata: Value =
            serde_json::from_slice(&response.body(MAX_RELEASE_METADATA).unwrap()).unwrap();
        // Exercise the real asset download without changing the published prerelease.
        metadata["prerelease"] = json!(false);
        let Check::Available(release) =
            select_release(&serde_json::to_vec(&metadata).unwrap(), "0.2.0").unwrap()
        else {
            panic!("Expected the older release asset to be available");
        };
        let bytes = download(&session, &release).unwrap();
        assert!(is_windows_x64(&bytes));
    }
}
