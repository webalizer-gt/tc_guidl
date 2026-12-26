//! Downloading clip files.
//!
//! Primary path: resolve the signed MP4 URL through Twitch's (unofficial) GQL
//! endpoint and download it directly. Fallback: an external `yt-dlp`.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use reqwest::blocking::Client;
use serde::Deserialize;

use crate::external::{find_executable, hide_console};

const GQL_URL: &str = "https://gql.twitch.tv/gql";
/// Public client id of the Twitch web player. Can be overridden in
/// `config.json` (`gql_client_id`) when Twitch rotates it.
pub const DEFAULT_GQL_CLIENT_ID: &str = "ue6666qo983tsx6so1t0vnawi233wa";

#[derive(Deserialize)]
struct GqlResponse {
    data: Option<GqlData>,
    #[serde(default)]
    errors: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct GqlData {
    clip: Option<GqlClip>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlClip {
    playback_access_token: Option<AccessToken>,
    #[serde(default)]
    video_qualities: Vec<VideoQuality>,
}

#[derive(Deserialize)]
struct AccessToken {
    signature: String,
    value: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VideoQuality {
    quality: String,
    #[serde(rename = "sourceURL")]
    source_url: String,
}

/// Returns the signed URL of the best available MP4 of a clip.
pub fn resolve_clip_url(http: &Client, gql_client_id: &str, slug: &str) -> Result<String> {
    let query = format!(
        r#"query{{clip(slug:"{slug}"){{playbackAccessToken(params:{{platform:"web",playerBackend:"mediaplayer",playerType:"site"}}){{signature value}} videoQualities{{quality sourceURL}}}}}}"#,
        slug = slug.replace(['"', '\\'], "")
    );
    let resp: GqlResponse = http
        .post(GQL_URL)
        .header("Client-ID", gql_client_id)
        .json(&serde_json::json!({ "query": query }))
        .timeout(Duration::from_secs(20))
        .send()
        .context("Twitch GQL request failed")?
        .error_for_status()
        .context("Twitch GQL request failed")?
        .json()
        .context("Invalid GQL response")?;

    if !resp.errors.is_empty() {
        bail!("Twitch GQL error: {}", serde_json::Value::from(resp.errors));
    }
    let clip = resp
        .data
        .and_then(|d| d.clip)
        .ok_or_else(|| anyhow!("Clip is no longer available"))?;
    let token = clip
        .playback_access_token
        .ok_or_else(|| anyhow!("No playback token for clip"))?;
    let best = clip
        .video_qualities
        .iter()
        .max_by_key(|q| q.quality.parse::<u32>().unwrap_or(0))
        .ok_or_else(|| anyhow!("No video sources for clip"))?;

    let mut url = reqwest::Url::parse(&best.source_url)?;
    url.query_pairs_mut()
        .append_pair("sig", &token.signature)
        .append_pair("token", &token.value);
    Ok(url.into())
}

/// Downloads `url` to `dest`, writing to a `.part` file first.
/// `progress` receives (bytes done, total bytes if known).
pub fn download_file(
    http: &Client,
    url: &str,
    dest: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<()> {
    let mut resp = http
        .get(url)
        .timeout(Duration::from_secs(600))
        .send()
        .context("Download request failed")?
        .error_for_status()
        .context("Download request failed")?;
    let total = resp.content_length();

    let part = part_path(dest);
    let result = (|| -> Result<()> {
        let mut file = File::create(&part).with_context(|| format!("Cannot create {}", part.display()))?;
        let mut buf = vec![0u8; 256 * 1024];
        let mut done = 0u64;
        loop {
            if cancel.load(Ordering::Relaxed) {
                bail!("Cancelled");
            }
            let n = resp.read(&mut buf).context("Download interrupted")?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])?;
            done += n as u64;
            progress(done, total);
        }
        file.flush()?;
        if let Some(total) = total
            && done != total
        {
            bail!("Incomplete download ({done} of {total} bytes)");
        }
        Ok(())
    })();

    match result {
        Ok(()) => std::fs::rename(&part, dest).with_context(|| format!("Cannot write {}", dest.display())),
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            Err(e)
        }
    }
}

fn part_path(dest: &Path) -> PathBuf {
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    dest.with_file_name(name)
}

pub fn find_ytdlp() -> Option<PathBuf> {
    find_executable("yt-dlp")
}

/// Fallback download through an external yt-dlp executable.
pub fn download_with_ytdlp(ytdlp: &Path, clip_url: &str, dest: &Path) -> Result<()> {
    let mut cmd = Command::new(ytdlp);
    cmd.args(["--quiet", "--no-warnings", "--no-part", "-o"])
        .arg(dest)
        .arg(clip_url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    hide_console(&mut cmd);
    let output = cmd.output().context("Failed to start yt-dlp")?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        bail!("yt-dlp failed: {}", err.trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Talks to Twitch, therefore ignored by default: `cargo test -- --ignored`
    #[test]
    #[ignore]
    fn resolves_and_downloads_public_clip() {
        let slug = std::env::var("TC_TEST_CLIP").unwrap_or("StylishTemperedStapleSoBayed-OPaA03ggwEKsICue".into());
        let http = Client::new();
        let url = resolve_clip_url(&http, DEFAULT_GQL_CLIENT_ID, &slug).unwrap();
        assert!(url.contains("sig=") && url.contains("token="));

        let dest = std::env::temp_dir().join(format!("tc_guidl_test_{}.mp4", std::process::id()));
        let mut calls = 0;
        download_file(&http, &url, &dest, &AtomicBool::new(false), &mut |_, _| calls += 1).unwrap();
        let mut head = [0u8; 8];
        File::open(&dest).unwrap().read_exact(&mut head).unwrap();
        std::fs::remove_file(&dest).unwrap();
        assert_eq!(&head[4..8], b"ftyp", "not an MP4 file");
        assert!(calls > 0);
    }
}
