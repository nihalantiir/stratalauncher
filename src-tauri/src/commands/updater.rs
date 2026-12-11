//! Self-update: checks the GitHub release manifest, downloads and verifies
//! a new build on demand, then hands off to `strata-updater.exe` to swap it in.

use crate::error::{AppError, AppResult};
use crate::state::AppState;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, State};
use tokio::io::AsyncWriteExt;

fn update_repo() -> String {
    crate::config::update_repo().unwrap_or_else(|| "nihalantiir/stratalauncher".to_string())
}

fn manifest_url() -> String {
    format!("https://github.com/{}/releases/latest/download/latest.json", update_repo())
}

/// The updater downloads and runs code, so it only takes this repo's own release assets.
fn is_release_asset_url(url: &str, repo: &str) -> bool {
    // Parsed, not prefix-matched on raw text: parsing resolves "../" segments.
    let Ok(parsed) = reqwest::Url::parse(url) else { return false };
    parsed.scheme() == "https"
        && parsed.host_str() == Some("github.com")
        && parsed.path().starts_with(&format!("/{repo}/releases/download/"))
}

/// Minisign key whose secret half lives only in the release CI's secrets,
/// so a hijacked GitHub account alone can't ship an update.
const UPDATE_PUBLIC_KEY: &str = "RWSfV/lDJEjU685zwvC0dDiJshkqW8740VDabwtj2rgS+47xOULgODTz";

fn verify_update_signature(bytes: &[u8], signature: Option<&str>) -> AppResult<()> {
    let signature = signature.ok_or_else(|| AppError::Other("The update isn't signed.".into()))?;
    let public_key = minisign_verify::PublicKey::from_base64(UPDATE_PUBLIC_KEY).expect("embedded key is valid");
    let signature = minisign_verify::Signature::decode(signature)
        .map_err(|e| AppError::Other(format!("Unreadable update signature: {e}")))?;
    public_key
        .verify(bytes, &signature, false)
        .map_err(|_| AppError::Other("The update's signature doesn't match. It was not installed.".into()))
}

#[derive(Debug, Deserialize)]
struct Manifest {
    version: String,
    windows: ManifestPlatform,
}

#[derive(Debug, Deserialize)]
struct ManifestPlatform {
    url: String,
    sha256: String,
    #[serde(default)]
    signature: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    pub version: String,
    pub download_url: String,
    pub sha256: String,
    #[serde(skip)]
    pub signature: Option<String>,
}

/// Dotted numeric version compare, no external semver crate; a shorter
/// version is treated as zero-padded (`"0.2"` == `"0.2.0"`).
fn is_newer(candidate: &str, current: &str) -> bool {
    let a: Vec<u32> = candidate.split('.').map(|s| s.parse().unwrap_or(0)).collect();
    let b: Vec<u32> = current.split('.').map(|s| s.parse().unwrap_or(0)).collect();
    for i in 0..a.len().max(b.len()) {
        let na = a.get(i).copied().unwrap_or(0);
        let nb = b.get(i).copied().unwrap_or(0);
        if na != nb {
            return na > nb;
        }
    }
    false
}

/// Shared by the Settings page's manual check and the periodic background
/// check in `sync.rs`, so both can never disagree on "is there an update."
pub async fn fetch_update_info(client: &reqwest::Client) -> AppResult<Option<UpdateInfo>> {
    let manifest: Manifest = client.get(manifest_url()).send().await?.error_for_status()?.json().await?;
    let current = env!("CARGO_PKG_VERSION");

    if !is_newer(&manifest.version, current) {
        return Ok(None);
    }

    Ok(Some(UpdateInfo {
        version: manifest.version,
        download_url: manifest.windows.url,
        sha256: manifest.windows.sha256,
        signature: manifest.windows.signature,
    }))
}

#[tauri::command]
pub async fn check_for_update(state: State<'_, AppState>) -> AppResult<Option<UpdateInfo>> {
    fetch_update_info(&state.http).await
}

#[tauri::command]
pub async fn install_update(app: AppHandle, state: State<'_, AppState>) -> AppResult<()> {
    // Re-read the feed here rather than taking a URL from the webview, so
    // script in the UI can never point the updater at its own payload.
    let info = fetch_update_info(&state.http).await?.ok_or_else(|| AppError::Other("No update is available.".into()))?;
    if !is_release_asset_url(&info.download_url, &update_repo()) {
        return Err(AppError::Other(format!("Refusing update from {}", info.download_url)));
    }
    let sha256 = info.sha256;
    let resp = state.http.get(&info.download_url).send().await?.error_for_status()?;
    let total = resp.content_length().unwrap_or(0) as usize;

    let zip_path = std::env::temp_dir().join(format!("strata-update-{}.zip", uuid::Uuid::new_v4()));
    let mut file = tokio::fs::File::create(&zip_path).await?;
    let mut hasher = Sha256::new();
    let mut completed = 0usize;
    let mut stream = resp.bytes_stream();

    crate::minecraft::download::emit_progress(&app, "update", 0, total);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
        completed += chunk.len();
        crate::minecraft::download::emit_progress(&app, "update", completed, total);
    }
    drop(file);

    let actual = hex::encode(hasher.finalize());
    if !actual.eq_ignore_ascii_case(&sha256) {
        let _ = tokio::fs::remove_file(&zip_path).await;
        return Err(AppError::ChecksumMismatch { file: zip_path.display().to_string(), expected: sha256, actual });
    }
    let zip_bytes = tokio::fs::read(&zip_path).await?;
    if let Err(e) = verify_update_signature(&zip_bytes, info.signature.as_deref()) {
        let _ = tokio::fs::remove_file(&zip_path).await;
        return Err(e);
    }
    drop(zip_bytes);

    let extract_dir = std::env::temp_dir().join(format!("strata-update-extract-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&extract_dir)?;
    {
        let zip_file = std::fs::File::open(&zip_path)?;
        let mut archive = zip::ZipArchive::new(zip_file).map_err(|e| AppError::Other(format!("bad update archive: {e}")))?;
        for name in ["strata.exe", "strata-updater.exe"] {
            let mut entry = archive
                .by_name(name)
                .map_err(|e| AppError::Other(format!("update archive is missing {name}: {e}")))?;
            let out_path = crate::fsutil::safe_join(&extract_dir, name, "update archive")?;
            let mut out_file = std::fs::File::create(&out_path)?;
            std::io::copy(&mut entry, &mut out_file)?;
        }
    }
    let _ = tokio::fs::remove_file(&zip_path).await;

    let new_exe = extract_dir.join("strata.exe");
    let new_updater = extract_dir.join("strata-updater.exe");

    let current_exe = std::env::current_exe()?;
    let exe_dir = current_exe
        .parent()
        .ok_or_else(|| AppError::Other("the running exe has no parent directory".into()))?;
    let target_updater = exe_dir.join("strata-updater.exe");
    std::fs::copy(&new_updater, &target_updater)?;

    std::process::Command::new(&target_updater)
        .arg("--pid")
        .arg(std::process::id().to_string())
        .arg("--new-exe")
        .arg(&new_exe)
        .arg("--target-exe")
        .arg(&current_exe)
        .spawn()?;

    app.exit(0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{is_release_asset_url, verify_update_signature};

    // Signed by the real release key via `tauri signer sign`, the same tool CI uses.
    const FIXTURE: &[u8] = b"strata update signature fixture";
    const FIXTURE_SIG: &str = "untrusted comment: signature from tauri secret key
RUSfV/lDJEjU6/24kjIw7rGN+83/B5xFvIZbyJ7J31k/3XQsx17793419JZF50DyDMoF2L6NFN9EcehTIcD8gYpxez8cs9MyFAU=
trusted comment: timestamp:1797030042\tfile:fixture.bin
Ff+a7rUSa92I3Gfs9y7UNKQXgmfi6VJtdpIqlj89p48SuRS5YoYC3A7sQOla/PGIKICBkGG6r1ia7+yHunrKDQ==
";

    #[test]
    fn signature_must_be_present_and_match_the_bytes() {
        assert!(verify_update_signature(FIXTURE, Some(FIXTURE_SIG)).is_ok());
        assert!(verify_update_signature(b"strata update signature fixturE", Some(FIXTURE_SIG)).is_err());
        assert!(verify_update_signature(FIXTURE, None).is_err());
        assert!(verify_update_signature(FIXTURE, Some("garbage")).is_err());
    }

    #[test]
    fn only_this_repos_release_assets_are_accepted() {
        let repo = "nihalantiir/stratalauncher";
        assert!(is_release_asset_url("https://github.com/nihalantiir/stratalauncher/releases/download/v0.2.1/s.zip", repo));
        assert!(!is_release_asset_url("http://github.com/nihalantiir/stratalauncher/releases/download/v0.2.1/s.zip", repo));
        assert!(!is_release_asset_url("https://github.com/evil/repo/releases/download/v1/s.zip", repo));
        assert!(!is_release_asset_url("https://github.com.evil.io/nihalantiir/stratalauncher/releases/download/a", repo));
        assert!(!is_release_asset_url("https://github.com/nihalantiir/stratalauncher/releases/download/../../../evil/x.zip", repo));
        assert!(!is_release_asset_url("https://evil.io/x.zip", repo));
    }
}
