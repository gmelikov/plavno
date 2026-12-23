mod youtube;

use anyhow::{Context, Result, ensure};
use std::{
    env, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

pub const JSON_PROVIDERS: [(&str, &str); 4] = [
    ("soundcloud", "SoundCloud"),
    ("spotify", "Spotify"),
    ("vk", "VK Music"),
    ("ytmusic", "YouTube Music"),
];

pub fn profile_path(source: &str) -> Result<PathBuf> {
    ensure!(
        JSON_PROVIDERS.iter().any(|(key, _)| *key == source),
        "Unknown source"
    );
    Ok(token_path()?.with_file_name(format!("{source}.json")))
}

type Registry = (
    Vec<Box<dyn crate::backend::Backend>>,
    Vec<crate::backend::Service>,
);

pub fn backends() -> Result<Registry> {
    backends_with_overrides(None, None)
}

pub fn backends_with_overrides(
    directory: Option<PathBuf>,
    seed: Option<(&str, &str)>,
) -> Result<Registry> {
    use crate::backend::{Backend, Bridge, Service, SoundCloud, Vk, YouTube};
    if let Some((source, seed)) = seed {
        ensure!(
            matches!(source, "ytmusic" | "soundcloud" | "spotify"),
            "--seed requires --source ytmusic, soundcloud or spotify"
        );
        ensure!(!seed.trim().is_empty(), "--seed requires a track ID or URL");
    }
    let mut backends: Vec<Box<dyn Backend>> = Vec::new();
    let mut services = Vec::new();
    match load() {
        Ok(token) => {
            backends.push(Box::new(yandex_with_token(token)));
            services.push(Service {
                key: "yandex",
                name: "Yandex Music",
                status: "Ready".into(),
                available: true,
                favorites: true,
                favorites_shuffle: true,
                wave_styles: true,
                allow_repeats: false,
            });
        }
        Err(error) => services.push(Service {
            key: "yandex",
            name: "Yandex Music",
            status: if error
                .downcast_ref::<io::Error>()
                .is_some_and(|io| io.kind() == io::ErrorKind::NotFound)
                || error.to_string().contains("plavno login yandex")
            {
                "Connect with: plavno login yandex".into()
            } else {
                format!("Unavailable: {error:#}")
            },
            available: false,
            favorites: true,
            favorites_shuffle: true,
            wave_styles: true,
            allow_repeats: false,
        }),
    }
    for (key, name) in JSON_PROVIDERS {
        let path = profile_path(key)?;
        let seed = seed
            .filter(|(source, _)| *source == key)
            .map(|(_, seed)| seed);
        let profile_state = plavno_platform::private_file(&path);
        let ready = matches!(profile_state, Ok(true))
            || (seed.is_some() && matches!(key, "ytmusic" | "soundcloud"));
        let backend = ready.then(|| -> Box<dyn Backend> {
            match key {
                "soundcloud" => Box::new(SoundCloud::new(path).with_seed(seed)),
                "vk" => Box::new(Vk::new(path)),
                "ytmusic" => Box::new(YouTube::new(path).with_seed(seed)),
                _ => Box::new(Bridge::new(key, name, path).with_seed(seed)),
            }
        });
        services.push(Service {
            key,
            name,
            available: ready,
            favorites: backend.as_ref().is_some_and(|b| b.supports_favorites()),
            favorites_shuffle: backend
                .as_ref()
                .is_some_and(|b| b.supports_favorites_shuffle()),
            wave_styles: backend.as_ref().is_some_and(|b| b.supports_wave_styles()),
            allow_repeats: false,
            status: if seed.is_some() && ready {
                "Session radio override".into()
            } else if ready {
                if key == "spotify" {
                    "Configured · native adapter required".into()
                } else if key == "ytmusic" {
                    "Configured · yt-dlp required".into()
                } else {
                    "Configured · native backend".into()
                }
            } else if matches!(profile_state, Ok(false)) {
                "Profile file must be private and not a symlink".into()
            } else if let Err(error) = &profile_state
                && error.kind() != io::ErrorKind::NotFound
            {
                format!("Profile unavailable: {error}")
            } else {
                format!("Connect with: plavno login {key}")
            },
        });
        backends.extend(backend);
    }
    let local = match directory {
        Some(path) => Ok(Some(validate_local_directory(&path)?)),
        None => local_directory(),
    };
    let (available, status) = match local {
        Ok(Some(path)) if path.is_dir() => {
            let status = format!("{} · recursive shuffle", path.display());
            backends.push(Box::new(crate::backend::LocalDirectory::new(path)?));
            (true, status)
        }
        Ok(Some(path)) => (false, format!("Directory unavailable: {}", path.display())),
        Ok(None) => (false, "Configure with: plavno local DIRECTORY".into()),
        Err(error) => (false, format!("Local settings unavailable: {error:#}")),
    };
    services.push(Service {
        key: "local",
        name: "Local music",
        status,
        available,
        favorites: false,
        favorites_shuffle: false,
        wave_styles: false,
        allow_repeats: true,
    });
    Ok((backends, services))
}

#[derive(serde::Serialize, serde::Deserialize)]
struct LocalSettings {
    directory: PathBuf,
}

fn local_directory() -> Result<Option<PathBuf>> {
    let path = token_path()?.with_file_name("local.json");
    if !path.try_exists()? {
        return Ok(None);
    }
    let settings: LocalSettings = serde_json::from_str(&crate::backend::web::private(&path)?)
        .context("Invalid local directory settings")?;
    Ok(Some(settings.directory))
}

fn validate_local_directory(path: &std::path::Path) -> Result<PathBuf> {
    let path = path.canonicalize().context("Local directory not found")?;
    ensure!(path.is_dir(), "Local music path must be a directory");
    Ok(path)
}

pub fn save_local_directory(path: &std::path::Path) -> Result<PathBuf> {
    let directory = validate_local_directory(path)?;
    let settings = LocalSettings {
        directory: directory.clone(),
    };
    save_private(
        &token_path()?.with_file_name("local.json"),
        &serde_json::to_vec_pretty(&settings)?,
    )?;
    Ok(directory)
}

pub fn yandex_with_token(token: String) -> crate::backend::Yandex {
    let directory = plavno_platform::cache_home().ok();
    match directory {
        Some(directory) => {
            crate::backend::Yandex::with_cache(token, directory.join("plavno/yandex-streams"))
        }
        None => crate::backend::Yandex::new(token),
    }
}

pub fn login_provider(source: &str) -> Result<()> {
    if matches!(source, "soundcloud" | "vk") {
        return crate::browser_login::login(source);
    }
    login_manual(source)
}

pub fn login_manual(source: &str) -> Result<()> {
    let path = profile_path(source)?;
    if source == "ytmusic" {
        return youtube::login(&path);
    }
    println!("Enter a JSON connection profile. See README for fields and optional dependencies.");
    let value = rpassword::prompt_password("Connection profile (hidden input): ")?;
    let profile = parse_profile(&value)?;
    save_private(&path, serde_json::to_vec(&profile)?.as_slice())?;
    println!("Profile saved to {}", path.display());
    Ok(())
}

fn parse_profile(value: &str) -> Result<serde_json::Value> {
    let profile: serde_json::Value =
        serde_json::from_str(value).map_err(|_| anyhow::anyhow!("Invalid JSON profile"))?;
    ensure!(
        profile.as_object().is_some_and(|obj| !obj.is_empty()),
        "The profile must be a non-empty JSON object"
    );
    Ok(profile)
}

pub(crate) fn save_cookie_profile(
    path: &Path,
    source: &str,
    existing: &serde_json::Value,
    mut profile: serde_json::Value,
    cookies: &str,
    auth: &str,
) -> Result<()> {
    let mut random = [0; 8];
    plavno_platform::Random::new()?.read_exact(&mut random)?;
    let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
    let cookie_path = path.with_file_name(format!("{source}.cookies-{suffix}.txt"));
    save_private(&cookie_path, cookies.as_bytes())?;
    profile["auth"] = auth.into();
    profile["cookies"] = cookie_path.to_string_lossy().as_ref().into();
    if let Err(error) = save_private(path, &serde_json::to_vec(&profile)?) {
        let _ = fs::remove_file(&cookie_path);
        return Err(error);
    }
    remove_managed_cookies(path, source, existing, auth);
    Ok(())
}

fn remove_managed_cookies(path: &Path, source: &str, existing: &serde_json::Value, auth: &str) {
    if let Some(old) = existing["cookies"].as_str().map(Path::new)
        && existing["auth"] == auth
        && old.parent() == path.parent()
        && old
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.starts_with(&format!("{source}.cookies-")) && s.ends_with(".txt"))
    {
        let _ = fs::remove_file(old);
    }
}

pub(crate) fn temp_path(parent: &Path, prefix: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut salt = [0u8; 4];
    let _ = plavno_platform::Random::new().and_then(|mut rng| rng.read_exact(&mut salt));
    parent.join(format!(
        ".{prefix}-{}-{seq}-{:08x}",
        std::process::id(),
        u32::from_ne_bytes(salt)
    ))
}

pub(crate) fn read_private(path: &Path) -> Result<String> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.custom_flags(libc::O_NOFOLLOW);
        let mut file = options.open(path)?;
        let meta = file.metadata()?;
        ensure!(
            meta.file_type().is_file() && meta.permissions().mode() & 0o077 == 0,
            "The file must be a private regular file and must not be a symlink"
        );
        let mut content = String::new();
        file.read_to_string(&mut content)?;
        Ok(content)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        ensure!(
            plavno_platform::private_file(path)?,
            "The file must be a private regular file and must not be a symlink"
        );
        options.custom_flags(
            plavno_platform::windows::sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
        );
        let mut file = options.open(path)?;
        ensure!(
            file.metadata()?.file_type().is_file(),
            "The file must be a private regular file and must not be a symlink"
        );
        let mut content = String::new();
        file.read_to_string(&mut content)?;
        Ok(content)
    }
}

pub(crate) fn save_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("Missing configuration directory")?;
    plavno_platform::private_directory(parent)?;
    let temp = temp_path(parent, "profile");
    let mut file = plavno_platform::private_options()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let result = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

fn token_path() -> Result<PathBuf> {
    let base = plavno_platform::config_home()?;
    Ok(base.join("plavno/yandex.token"))
}

pub fn load() -> Result<String> {
    if let Ok(token) = env::var("YANDEX_MUSIC_TOKEN") {
        ensure!(!token.trim().is_empty(), "YANDEX_MUSIC_TOKEN is empty");
        return Ok(token.trim().into());
    }
    let path = token_path()?;
    let token = match read_private(&path) {
        Ok(token) => token,
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|io| io.kind() == io::ErrorKind::NotFound) =>
        {
            anyhow::bail!("To sign in, run: plavno login yandex");
        }
        Err(error) => return Err(error),
    };
    ensure!(
        !token.trim().is_empty(),
        "The token is empty; run plavno login yandex"
    );
    Ok(token.trim().into())
}

pub fn wave_styles() -> Result<std::collections::HashMap<String, crate::backend::WaveStyle>> {
    let path = token_path()?.with_file_name("wave-styles.json");
    let raw = match read_private(&path) {
        Ok(raw) => raw,
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|io| io.kind() == io::ErrorKind::NotFound) =>
        {
            return Ok(Default::default());
        }
        Err(error) => return Err(error),
    };
    serde_json::from_str(&raw).context("Invalid wave style settings")
}

pub fn save_wave_styles(
    styles: &std::collections::HashMap<String, crate::backend::WaveStyle>,
) -> Result<()> {
    let path = token_path()?.with_file_name("wave-styles.json");
    save_private(&path, &serde_json::to_vec_pretty(styles)?)
}

pub fn login() -> Result<()> {
    let token = rpassword::prompt_password("Yandex Music OAuth token (hidden input): ")?;
    ensure!(!token.trim().is_empty(), "The token is empty");
    let path = token_path()?;
    save_private(&path, token.trim().as_bytes())?;
    println!("Token saved to {}", path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_save_private_calls_do_not_collide_in_the_same_directory() {
        let dir = std::env::temp_dir().join(format!("plavno-config-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        plavno_platform::private_directory(&dir).unwrap();
        let workers: Vec<_> = (0..8)
            .map(|i| {
                let path = dir.join(format!("file-{i}.json"));
                std::thread::spawn(move || {
                    for iter in 0..20 {
                        save_private(&path, format!("{i}:{iter}").as_bytes()).unwrap();
                    }
                    assert_eq!(read_private(&path).unwrap(), format!("{i}:19"));
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn read_private_rejects_symlinks_and_world_readable_files() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = std::env::temp_dir().join(format!("plavno-private-read-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        plavno_platform::private_directory(&dir).unwrap();
        let target = dir.join("secret.txt");
        save_private(&target, b"token").unwrap();
        assert_eq!(read_private(&target).unwrap(), "token");

        let link = dir.join("link.txt");
        symlink(&target, &link).unwrap();
        assert!(read_private(&link).is_err());

        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_private(&target).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
