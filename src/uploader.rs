use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

const MEDAL_API_BASE: &str = "https://api-v2.medal.tv";
const MEDAL_DEFAULT_CATEGORY_ID: &str = "3_6Tqqmcd"; // "Discover"
const MEDAL_CONTENT_TYPE_CLIP: u64 = 15;
/// Uploads start out private to the owner's library (a draft).
const MEDAL_PRIVACY_DRAFT: u64 = 3;
/// What the Medal app sets to share a clip: viewable by anyone with the link.
const MEDAL_PRIVACY_SHARED: u64 = 5;
const PUBLISH_CHECKS: u32 = 90;

/// A helper program that must not flash a console window.
pub fn hidden_command(program: &str) -> Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = Command::new(program);
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

/// Pluggable clip uploader interface.
pub trait ClipUploader: Send + Sync {
    fn upload(&self, clip_path: &Path) -> Result<String>;
}

/// Uploads clips as a multipart/form-data file to an HTTP/Discord webhook.
pub struct WebhookUploader {
    pub url: String,
}

impl ClipUploader for WebhookUploader {
    fn upload(&self, clip_path: &Path) -> Result<String> {
        let file_arg = format!("file=@{}", clip_path.display());
        let output = hidden_command("curl.exe")
            .args(["-sS", "-f", "-F", &file_arg, &self.url])
            .output()
            .context("Failed to execute curl.exe for webhook upload")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("Webhook upload failed: {stderr}");
        }

        Ok(format!("Uploaded to {}", self.url))
    }
}

/// Uploads clips to Medal.tv's servers using a user-supplied session/auth token.
/// Supports both `<userId>,<key>` and base64-JSON `medal-auth` cookie tokens.
pub struct MedalUploader {
    pub auth_token: String,
    pub api_base: String,
    /// Pause between checks that Medal has made the clip shareable.
    pub retry_wait: Duration,
}

impl MedalUploader {
    pub fn new(auth_token: String) -> Self {
        Self {
            auth_token,
            api_base: MEDAL_API_BASE.to_string(),
            retry_wait: Duration::from_secs(2),
        }
    }
}

impl ClipUploader for MedalUploader {
    fn upload(&self, clip_path: &Path) -> Result<String> {
        let x_auth = parse_medal_auth(&self.auth_token)?;
        let metadata = std::fs::metadata(clip_path)
            .with_context(|| format!("Failed to read clip metadata: {}", clip_path.display()))?;
        let content_length = metadata.len();
        let title = clip_path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Rust Medal Clip");
        let video_length_secs = crate::thumbnail::mp4_duration_secs(clip_path)
            .map(|s| s.max(1.0))
            .unwrap_or(15.0);

        // Step 1: Create draft content entry.
        let create_url = format!("{}/users/@me/content", self.api_base);
        let create_body = json!({
            "categoryId": MEDAL_DEFAULT_CATEGORY_ID,
            "contentTitle": title,
            "contentType": MEDAL_CONTENT_TYPE_CLIP,
            "videoLengthSeconds": video_length_secs,
            "privacy": MEDAL_PRIVACY_DRAFT,
        });
        let created = curl_post_json(&create_url, Some(&x_auth), &create_body)
            .context("Medal Step 1 (create content) failed")?;
        let content_id = created["contentId"]
            .as_str()
            .context("Medal Step 1 response missing contentId")?
            .to_string();

        // Step 2: Ask for it to be shared before sending the video, as the Medal app does.
        let content_url = format!("{}/content/{content_id}", self.api_base);
        let publish_body = json!({ "publishType": "manual", "privacy": MEDAL_PRIVACY_SHARED });
        curl_post_json(&content_url, Some(&x_auth), &publish_body)
            .context("Medal Step 2 (publish) failed")?;

        // Step 3a: Request signed GCS resumable upload URL.
        let upload_init_url = format!("{}/uploads/content?contentId={content_id}", self.api_base);
        let upload_init_body = json!({
            "resumable": true,
            "contentLength": content_length,
            "contentType": "video/mp4",
        });
        let upload_init = curl_post_json(&upload_init_url, Some(&x_auth), &upload_init_body)
            .context("Medal Step 3a (init upload) failed")?;
        let signed_url = upload_init["signedUrl"]
            .as_str()
            .context("Medal Step 3a response missing signedUrl")?;

        let task_id = upload_init["taskId"]
            .as_str()
            .context("Medal Step 3a response missing taskId")?;

        // Step 3b: Start GCS resumable upload session to obtain Location URL.
        let resumable_location =
            curl_start_gcs_resumable(signed_url).context("Medal Step 3b (start GCS upload) failed")?;

        // Step 3c: PUT the MP4 bytes to the resumable session URL.
        curl_put_file(&resumable_location, clip_path)
            .context("Medal Step 3c (PUT MP4 bytes) failed")?;

        // Step 3d: Report the checksum. Medal ignores the video until this arrives.
        let bytes = std::fs::read(clip_path).context("Failed to read the clip")?;
        let checksum = json!({ "crc32c": base64(&crc32c(&bytes).to_be_bytes()) });
        let checksum_url = format!("{}/tasks/{task_id}/checksum", self.api_base);
        curl_post_json(&checksum_url, Some(&x_auth), &checksum)
            .context("Medal Step 3d (checksum) failed")?;

        // Step 4: Confirm the sharing setting now that the video is there.
        let confirm_body = json!({
            "privacy": MEDAL_PRIVACY_SHARED,
            "videoLengthSeconds": video_length_secs,
        });
        curl_post_json(&content_url, Some(&x_auth), &confirm_body)
            .context("Medal Step 4 (confirm sharing) failed")?;

        let link = self
            .wait_for_share_link(&content_url, &x_auth)
            .with_context(|| format!("Medal clip {content_id}"))?;
        Ok(format!("Uploaded to Medal.tv: {link}"))
    }
}

impl MedalUploader {
    /// Asks Medal until it reports the clip as shareable, and returns its link.
    fn wait_for_share_link(&self, content_url: &str, x_auth: &str) -> Result<String> {
        let mut state = Value::Null;
        for _ in 0..PUBLISH_CHECKS {
            let content = curl_get_json(content_url, x_auth)
                .context("Medal Step 5 (check publish) failed")?;
            if content["state"]["isShareable"] == true
                && let Some(link) = content["contentShareUrl"].as_str()
            {
                return Ok(link.to_string());
            }
            state = content["state"].clone();
            std::thread::sleep(self.retry_wait);
        }
        bail!("Medal received the clip but it is not shareable yet (state: {state})")
    }
}

/// Normalizes either `<userId>,<key>` or a base64-encoded JSON `medal-auth` cookie
/// (`{"userId":"...","key":"mdl_..."}`) into the `x-authentication` header value.
pub fn parse_medal_auth(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_matches('"').trim();
    if trimmed.is_empty() {
        bail!("Medal auth token is empty");
    }

    if !trimmed.starts_with('{') && !trimmed.starts_with("eyJ") {
        if let Some((user_id, key)) = trimmed.split_once(',') {
            let user_id = user_id.trim();
            let key = key.trim();
            if !user_id.is_empty() && !key.is_empty() {
                return Ok(format!("{user_id},{key}"));
            }
        }
    }

    let json_bytes = if trimmed.starts_with('{') {
        trimmed.as_bytes().to_vec()
    } else {
        decode_base64(trimmed).context("Failed to base64-decode Medal auth token")?
    };

    let parsed: Value =
        serde_json::from_slice(&json_bytes).context("Medal auth token is not valid JSON")?;

    let extract_id = |v: &Value| -> Option<String> {
        v.as_str()
            .map(|s| s.to_string())
            .or_else(|| v.as_u64().map(|n| n.to_string()))
            .or_else(|| v.as_i64().map(|n| n.to_string()))
    };

    let user_id = extract_id(&parsed["userId"])
        .or_else(|| extract_id(&parsed["auth"]["userId"]))
        .or_else(|| extract_id(&parsed["id"]))
        .context("Medal auth JSON missing userId")?;
    let key = parsed["key"]
        .as_str()
        .or_else(|| parsed["auth"]["key"].as_str())
        .context("Medal auth JSON missing key")?;

    if user_id.is_empty() || key.is_empty() {
        bail!("Medal auth JSON has empty userId or key");
    }

    Ok(format!("{user_id},{key}"))
}

/// CRC-32C (Castagnoli), the checksum Google Cloud Storage and Medal use.
fn crc32c(data: &[u8]) -> u32 {
    let table: [u32; 256] = std::array::from_fn(|i| {
        (0..8).fold(i as u32, |c, _| {
            (c >> 1) ^ if c & 1 == 1 { 0x82F6_3B78 } else { 0 }
        })
    });
    !data.iter().fold(!0u32, |crc, &b| {
        table[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8)
    })
}

fn base64(data: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    data.chunks(3)
        .flat_map(|chunk| {
            let mut block = [0u8; 4];
            block[1..1 + chunk.len()].copy_from_slice(chunk);
            let n = u32::from_be_bytes(block);
            (0..4).map(move |i| {
                if i <= chunk.len() {
                    ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char
                } else {
                    '='
                }
            })
        })
        .collect()
}

fn decode_base64(input: &str) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;

    for b in input.bytes() {
        if b == b'=' || b.is_ascii_whitespace() {
            continue;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => bail!("Invalid base64 byte: 0x{b:02x}"),
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }

    Ok(out)
}

fn curl_post_json(url: &str, x_auth: Option<&str>, body: &Value) -> Result<Value> {
    let payload = serde_json::to_vec(body)?;
    let mut cmd = hidden_command("curl.exe");
    cmd.args([
        "-sS",
        "-X",
        "POST",
        "-w",
        "\n%{http_code}",
        "-H",
        "Content-Type: application/json",
        "--data-binary",
        "@-",
    ]);
    if let Some(auth) = x_auth {
        cmd.args(["-H", &format!("x-authentication: {auth}")]);
    }
    cmd.arg(url)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().context("Failed to spawn curl.exe")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(&payload)?;
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("curl.exe failed: {stderr}");
    }

    let raw = String::from_utf8_lossy(&output.stdout);
    let (resp_body, status_str) = raw
        .trim_end()
        .rsplit_once('\n')
        .unwrap_or(("", raw.trim()));
    let status: u16 = status_str
        .trim()
        .parse()
        .with_context(|| format!("Unexpected HTTP status output: {status_str}"))?;

    if !(200..300).contains(&status) {
        bail!("HTTP {status}: {resp_body}");
    }

    // Some endpoints answer with nothing.
    if resp_body.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(resp_body)
        .with_context(|| format!("Invalid JSON response from {url}: {resp_body}"))
}

fn curl_get_json(url: &str, x_auth: &str) -> Result<Value> {
    let output = hidden_command("curl.exe")
        .args(["-sS", "-f", "-H", &format!("x-authentication: {x_auth}"), url])
        .output()
        .context("Failed to execute curl.exe")?;
    if !output.status.success() {
        bail!("curl.exe failed: {}", String::from_utf8_lossy(&output.stderr));
    }
    serde_json::from_slice(&output.stdout).with_context(|| format!("Invalid JSON from {url}"))
}

fn curl_start_gcs_resumable(signed_url: &str) -> Result<String> {
    let output = hidden_command("curl.exe")
        .args([
            "-sS",
            "-i",
            "-X",
            "POST",
            "-H",
            "x-goog-resumable: start",
            "-H",
            "Content-Type: video/mp4",
            "-H",
            "Content-Length: 0",
            signed_url,
        ])
        .output()
        .context("Failed to execute curl.exe for GCS resumable start")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("GCS resumable start failed: {stderr}");
    }

    let raw = String::from_utf8_lossy(&output.stdout);
    let status_line = raw.lines().next().unwrap_or("");
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if !(200..300).contains(&status_code) {
        bail!("GCS resumable start returned '{status_line}': {raw}");
    }

    for line in raw.lines() {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("location") {
                let loc = value.trim();
                if !loc.is_empty() {
                    return Ok(loc.to_string());
                }
            }
        }
    }

    bail!("GCS resumable start response missing Location header")
}

fn curl_put_file(upload_url: &str, clip_path: &Path) -> Result<()> {
    let output = hidden_command("curl.exe")
        .args([
            "-sS",
            "-X",
            "PUT",
            "-w",
            "\n%{http_code}",
            "-H",
            "Content-Type: video/mp4",
            "--upload-file",
        ])
        .arg(clip_path)
        .arg(upload_url)
        .output()
        .context("Failed to execute curl.exe for MP4 upload")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("MP4 PUT failed: {stderr}");
    }

    let raw = String::from_utf8_lossy(&output.stdout);
    let (resp_body, status_str) = raw
        .trim_end()
        .rsplit_once('\n')
        .unwrap_or(("", raw.trim()));
    let status: u16 = status_str
        .trim()
        .parse()
        .with_context(|| format!("Unexpected HTTP status output: {status_str}"))?;

    if !(200..300).contains(&status) {
        bail!("MP4 PUT returned HTTP {status}: {resp_body}");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{ClipUploader, MedalUploader, parse_medal_auth};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// Stands in for Medal and its storage. A clip becomes shareable only after
    /// it is published, as the real service behaves.
    fn fake_medal(publish_works: bool) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let log = Arc::new(Mutex::new(Vec::new()));
        let (url, seen) = (base.clone(), Arc::clone(&log));
        std::thread::spawn(move || {
            let (mut published, mut verified) = (false, false);
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream);
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                let (mut length, mut expects) = (0usize, false);
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let line = line.to_ascii_lowercase();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = line.strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap();
                    }
                    expects |= line.starts_with("expect:");
                }
                if expects {
                    reader.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let body = String::from_utf8_lossy(&body).into_owned();
                let mut words = request.split_whitespace();
                let route = format!("{} {}", words.next().unwrap(), words.next().unwrap());
                seen.lock().unwrap().push(format!("{route} {body}"));
                // crc32c of b"not really a video"
                verified |= route == "POST /tasks/t/checksum"
                    && body == format!(r#"{{"crc32c":"{}"}}"#, super::base64(&super::crc32c(b"not really a video").to_be_bytes()));
                published |= publish_works && verified && body.contains("videoLength");

                let reply = match route.as_str() {
                    "POST /users/@me/content" => r#"{"contentId":"abc"}"#.to_string(),
                    "POST /uploads/content?contentId=abc" => format!(
                        r#"{{"signedUrl":"{url}/gcs","taskId":"t","temporaryAssetUrl":"x"}}"#
                    ),
                    "GET /content/abc" if published => {
                        r#"{"state":{"isShareable":true},"contentShareUrl":"https://medal.tv/games/x/clips/abc"}"#.to_string()
                    }
                    "GET /content/abc" => r#"{"state":{"type":"draft","isShareable":false}}"#.to_string(),
                    _ => "{}".to_string(),
                };
                let location = if route == "POST /gcs" {
                    format!("Location: {url}/session\r\n")
                } else {
                    String::new()
                };
                write!(
                    reader.get_mut(),
                    "HTTP/1.1 200 OK\r\n{location}Content-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                )
                .unwrap();
            }
        });
        (base, log)
    }

    fn upload_to_fake(publish_works: bool) -> (anyhow::Result<String>, Vec<String>) {
        let (api_base, log) = fake_medal(publish_works);
        let clip = std::env::temp_dir().join(format!(
            "rm_upload_{publish_works}_{}.mp4",
            std::process::id()
        ));
        std::fs::write(&clip, b"not really a video").unwrap();
        let mut uploader = MedalUploader::new("1,key".to_string());
        uploader.api_base = api_base;
        uploader.retry_wait = std::time::Duration::from_millis(1);
        let result = uploader.upload(&clip);
        std::fs::remove_file(&clip).unwrap();
        let log = log.lock().unwrap().clone();
        (result, log)
    }

    #[test]
    fn upload_publishes_the_draft_and_returns_medals_link() {
        let (result, log) = upload_to_fake(true);
        assert_eq!(
            result.unwrap(),
            "Uploaded to Medal.tv: https://medal.tv/games/x/clips/abc"
        );
        // Same order as the Medal app: mark shared, send the video, confirm.
        let order: Vec<&str> = log
            .iter()
            .filter_map(|r| match r {
                r if r.starts_with("POST /content/abc") && r.contains("publishType") => Some("publish"),
                r if r.starts_with("PUT /session") => Some("video"),
                r if r.starts_with("POST /tasks/t/checksum") => Some("checksum"),
                r if r.starts_with("POST /content/abc") => Some("confirm"),
                _ => None,
            })
            .collect();
        assert_eq!(order, ["publish", "video", "checksum", "confirm"], "{log:#?}");
    }

    #[test]
    fn checksum_matches_the_published_crc32c_value() {
        let crc = super::crc32c(b"123456789");
        assert_eq!(crc, 0xE306_9283);
        assert_eq!(super::base64(&crc.to_be_bytes()), "4waSgw==");
    }

    #[test]
    fn upload_that_stays_a_draft_is_an_error() {
        let (result, _) = upload_to_fake(false);
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("not shareable"), "{error}");
    }

    #[test]
    fn parses_comma_separated_token() {
        assert_eq!(
            parse_medal_auth("123456789,mdl_abc123").unwrap(),
            "123456789,mdl_abc123"
        );
    }

    #[test]
    fn parses_base64_medal_auth_cookie() {
        // {"userId":"123456789","key":"mdl_testkey","auth":{"key":"mdl_testkey","userId":"123456789"}}
        let b64 = "eyJ1c2VySWQiOiIxMjM0NTY3ODkiLCJrZXkiOiJtZGxfdGVzdGtleSIsImF1dGgiOnsia2V5IjoibWRsX3Rlc3RrZXkiLCJ1c2VySWQiOiIxMjM0NTY3ODkifX0";
        assert_eq!(parse_medal_auth(b64).unwrap(), "123456789,mdl_testkey");
    }

    #[test]
    fn rejects_empty_or_invalid_token() {
        assert!(parse_medal_auth("   ").is_err());
        assert!(parse_medal_auth("not-valid-base64-or-pair").is_err());
    }
}
