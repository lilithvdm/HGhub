//! 把一条已经建立好的播放会话整集下载到磁盘。
//!
//! 输入是宿主媒体代理改写后的播放清单（`http://127.0.0.1:<port>/hpp/<会话>/...`），
//! 所以下载只经过本机代理：不需要插件、Cookie 或上游鉴权，也不会把上游地址暴露出去。
//! 输出是解密后的 MPEG-TS 原始流，不转码、不重新编码，体积等于片源码率。

use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde_json::json;
use tokio::io::AsyncWriteExt;

use crate::{native, PluginError, Result};

/// 下载进度：已完成分片、总分片、累计写入字节。
#[derive(Clone, Copy)]
pub struct Progress {
    pub done: usize,
    pub total: usize,
    pub bytes: u64,
}

/// 同时在途的分片数。线路按连接限速（实测单条约 50–85 KB/s），分片之间没有依赖，
/// 所以这里开得比播放请求宽：16 路能把 0.2 MB/s 拉到 1 MB/s 量级。
const CONCURRENCY: usize = 16;

/// 最多跟随几层清单（主清单 → 变体清单）。
const DEPTH: usize = 3;

/// 单个分片/清单请求最多试几次。这条线路会周期性掉包，一次失败就丢弃整集太亏；
/// 失败后仍保留 `.part` 半成品，用户再点一次「下载本集」会从断点接着写。
const ATTEMPTS: usize = 4;

/// 重试退避的基数（第 n 次等 n×500ms）。
const RETRY_DELAY: Duration = Duration::from_millis(500);

/// 把 `url` 指向的整集写入 `dest`，返回写入字节数。
pub async fn episode(url: &str, dest: &Path, progress: &(dyn Fn(Progress) + Sync)) -> Result<u64> {
    // Downloads obey the same route as playback, so a system/custom proxy is
    // honoured instead of silently going direct.
    let config = crate::proxy::snapshot();
    let client = crate::proxy::configure(
        reqwest::Client::builder().timeout(std::time::Duration::from_secs(120)),
        &config,
    )
    .map_err(|_| PluginError::internal("无法创建下载客户端"))?
    .build()
    .map_err(|_| PluginError::internal("无法创建下载客户端"))?;
    let mut direct = None;
    let mut target = url.to_string();
    let mut text = String::new();
    for _ in 0..DEPTH {
        text = match fetch_retry(&client, &target).await {
            Ok(text) => text,
            // The proxy may not reach this host at all; the local path usually can.
            Err(error) if crate::proxy::mode() != crate::proxy::Mode::Off => {
                let fallback = direct.get_or_insert_with(|| {
                    reqwest::Client::builder()
                        .timeout(std::time::Duration::from_secs(120))
                        .no_proxy()
                        .build()
                });
                match fallback {
                    Ok(fallback) => match fetch_retry(fallback, &target).await {
                        Ok(text) => text,
                        Err(_) => return Err(error),
                    },
                    Err(_) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        };
        match variant(&text) {
            Some(next) => target = next,
            None => break,
        }
    }
    let plan = parse(&text)?;
    let Plan {
        segments,
        key,
        iv,
        map,
        sequence,
    } = plan;
    let key = match &key {
        Some(url) => Some(fetch_bytes_retry(&client, url).await?),
        None => None,
    };
    let total = segments.len();
    // 断在半路时留下的半成品：接着写，不从头再来（线路会掉，重下几百 MB 太贵）。
    let part = std::path::PathBuf::from(format!("{}.part", dest.display()));
    let sidecar = std::path::PathBuf::from(format!("{}.part.json", dest.display()));
    let (done0, bytes0) = match resume_point(&sidecar, &part, total).await {
        Some(point) => point,
        None => {
            let _ = tokio::fs::remove_file(&part).await;
            let _ = tokio::fs::remove_file(&sidecar).await;
            (0, 0)
        }
    };
    let file = if done0 > 0 {
        tokio::fs::OpenOptions::new().append(true).open(&part).await
    } else {
        tokio::fs::File::create(&part).await
    }
    .map_err(|_| PluginError::new("DOWNLOAD_FAILED", "无法写入所选位置"))?;
    let mut writer = tokio::io::BufWriter::new(file);
    let mut bytes = bytes0;
    // 进度按字节上报：一次分片要几秒到几十秒，只在分片完成时回调会让界面长时间停在 0%。
    let received = Arc::new(AtomicU64::new(bytes0));
    let finished = Arc::new(AtomicUsize::new(done0));
    let last_emit = Arc::new(Mutex::new(Instant::now() - Duration::from_millis(250)));
    if let Some(map) = &map {
        if done0 == 0 {
            let init = fetch_bytes_retry(&client, map).await?;
            write(&mut writer, &init).await?;
            bytes += init.len() as u64;
            received.fetch_add(init.len() as u64, Ordering::Relaxed);
        }
    }
    // 并发拉取、按顺序落盘：分片是天然的并行单位，抢的是同一条线路的等待时间。
    let mut pending = futures_util::stream::iter(segments.into_iter().enumerate().skip(done0).map(|(index, segment)| {
        let client = client.clone();
        let key = key.clone();
        let iv = iv.clone();
        let received = received.clone();
        let finished = finished.clone();
        let last_emit = last_emit.clone();
        async move {
            let mut attempt = 0usize;
            let mut data = loop {
                let attempt_bytes = Arc::new(AtomicU64::new(0));
                let counter = attempt_bytes.clone();
                let tick = received.clone();
                let emit = last_emit.clone();
                let counter_done = finished.clone();
                let fetched = fetch_stream(&client, segment.as_str(), move |chunk| {
                    counter.fetch_add(chunk as u64, Ordering::Relaxed);
                    let now = tick.fetch_add(chunk as u64, Ordering::Relaxed) + chunk as u64;
                    let mut guard = match emit.lock() {
                        Ok(guard) => guard,
                        Err(_) => return,
                    };
                    if guard.elapsed() < Duration::from_millis(200) {
                        return;
                    }
                    *guard = Instant::now();
                    drop(guard);
                    progress(Progress {
                        done: counter_done.load(Ordering::Relaxed),
                        total,
                        bytes: now,
                    });
                })
                .await;
                match fetched {
                    Ok(value) => break value,
                    Err(error) => {
                        // 这一次白跑的部分从进度里扣回去，界面不会因为重试虚高。
                        received.fetch_sub(attempt_bytes.load(Ordering::Relaxed), Ordering::Relaxed);
                        attempt += 1;
                        if attempt >= ATTEMPTS {
                            return Err(error);
                        }
                        tokio::time::sleep(RETRY_DELAY * attempt as u32).await;
                    }
                }
            };
            if let Some(key) = key {
                let iv = iv.unwrap_or_else(|| sequence_iv(sequence + index as u64));
                data = native::aes_transform(
                    &json!({"mode": "cbc", "padding": "pkcs7"}),
                    key,
                    iv,
                    data,
                    Vec::new(),
                    false,
                )
                .map_err(|_| PluginError::new("DOWNLOAD_FAILED", "分片解密失败"))?;
            }
            Ok::<_, PluginError>(data)
        }
    }))
    .buffered(CONCURRENCY);
    let mut done = done0;
    while let Some(data) = pending.next().await {
        let data = data?;
        write(&mut writer, &data).await?;
        bytes += data.len() as u64;
        done += 1;
        finished.store(done, Ordering::Relaxed);
        let _ = tokio::fs::write(&sidecar, json!({"done": done, "bytes": bytes}).to_string()).await;
        progress(Progress {
            done,
            total,
            bytes: received.load(Ordering::Relaxed).max(bytes),
        });
    }
    writer
        .flush()
        .await
        .map_err(|_| PluginError::new("DOWNLOAD_FAILED", "写入文件失败"))?;
    drop(writer);
    tokio::fs::rename(&part, dest)
        .await
        .map_err(|_| PluginError::new("DOWNLOAD_FAILED", "无法保存文件"))?;
    let _ = tokio::fs::remove_file(&sidecar).await;
    Ok(bytes)
}

/// 上次中断留下的 `.part` 与计数文件还能接上时，返回（已完成分片, 已写字节）。
async fn resume_point(sidecar: &Path, part: &Path, total: usize) -> Option<(usize, u64)> {
    let text = tokio::fs::read_to_string(sidecar).await.ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let done = value.get("done")?.as_u64()? as usize;
    let bytes = value.get("bytes")?.as_u64()?;
    let len = tokio::fs::metadata(part).await.ok()?.len();
    if done == 0 || done > total || len != bytes {
        return None;
    }
    Some((done, bytes))
}

async fn fetch_retry(client: &reqwest::Client, url: &str) -> Result<String> {
    let mut attempt = 0usize;
    loop {
        match fetch(client, url).await {
            Ok(text) => return Ok(text),
            Err(error) => {
                attempt += 1;
                if attempt >= ATTEMPTS {
                    return Err(error);
                }
                tokio::time::sleep(RETRY_DELAY * attempt as u32).await;
            }
        }
    }
}

async fn fetch_bytes_retry(client: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    let mut attempt = 0usize;
    loop {
        match fetch_bytes(client, url).await {
            Ok(data) => return Ok(data),
            Err(error) => {
                attempt += 1;
                if attempt >= ATTEMPTS {
                    return Err(error);
                }
                tokio::time::sleep(RETRY_DELAY * attempt as u32).await;
            }
        }
    }
}

async fn write(writer: &mut tokio::io::BufWriter<tokio::fs::File>, data: &[u8]) -> Result<()> {
    writer
        .write_all(data)
        .await
        .map_err(|_| PluginError::new("DOWNLOAD_FAILED", "写入文件失败"))
}

async fn fetch(client: &reqwest::Client, url: &str) -> Result<String> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|_| PluginError::new("DOWNLOAD_FAILED", "无法连接媒体代理"))?;
    if !response.status().is_success() {
        return Err(PluginError::new(
            "DOWNLOAD_FAILED",
            format!("媒体代理返回 HTTP {}", response.status().as_u16()),
        ));
    }
    response
        .text()
        .await
        .map_err(|_| PluginError::new("DOWNLOAD_FAILED", "播放清单读取失败"))
}

async fn fetch_bytes(client: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|_| PluginError::new("DOWNLOAD_FAILED", "下载中断，请重试"))?;
    if !response.status().is_success() {
        return Err(PluginError::new(
            "DOWNLOAD_FAILED",
            format!("媒体代理返回 HTTP {}", response.status().as_u16()),
        ));
    }
    Ok(response
        .bytes()
        .await
        .map_err(|_| PluginError::new("DOWNLOAD_FAILED", "下载中断，请重试"))?
        .to_vec())
}

/// 与 `fetch_bytes` 相同，但边收边报字节数，让进度条在分片下载途中也能动。
async fn fetch_stream(
    client: &reqwest::Client,
    url: &str,
    mut on_chunk: impl FnMut(usize),
) -> Result<Vec<u8>> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|_| PluginError::new("DOWNLOAD_FAILED", "下载中断，请重试"))?;
    if !response.status().is_success() {
        return Err(PluginError::new(
            "DOWNLOAD_FAILED",
            format!("媒体代理返回 HTTP {}", response.status().as_u16()),
        ));
    }
    let mut data = Vec::with_capacity(1 << 20);
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| PluginError::new("DOWNLOAD_FAILED", "下载中断，请重试"))?;
        on_chunk(chunk.len());
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

/// 主清单里第一条变体地址；播放清单没有 `#EXT-X-STREAM-INF` 时返回 `None`。
fn variant(text: &str) -> Option<String> {
    let mut pending = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with("#EXT-X-STREAM-INF") {
            pending = true;
        } else if pending && !line.is_empty() && !line.starts_with('#') {
            return Some(line.to_string());
        }
    }
    None
}

struct Plan {
    segments: Vec<String>,
    key: Option<String>,
    iv: Option<Vec<u8>>,
    map: Option<String>,
    sequence: u64,
}

fn parse(text: &str) -> Result<Plan> {
    if text.contains("#EXT-X-BYTERANGE") {
        return Err(PluginError::new(
            "UNSUPPORTED",
            "该片源使用分段字节范围清单，暂不支持下载",
        ));
    }
    let mut plan = Plan {
        segments: Vec::new(),
        key: None,
        iv: None,
        map: None,
        sequence: 0,
    };
    for line in text.lines().map(str::trim) {
        if line.is_empty() {
            continue;
        }
        if let Some(value) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            plan.sequence = value.trim().parse().unwrap_or(0);
        } else if line.starts_with("#EXT-X-KEY:") {
            let method = attribute(line, "METHOD").unwrap_or_default();
            if method.eq_ignore_ascii_case("AES-128") {
                plan.key = attribute(line, "URI");
                plan.iv = attribute(line, "IV").and_then(|iv| hex(&iv));
            } else if method.eq_ignore_ascii_case("NONE") {
                plan.key = None;
                plan.iv = None;
            } else if !method.is_empty() {
                return Err(PluginError::new(
                    "UNSUPPORTED",
                    format!("该片源使用 {method} 加密，暂不支持下载"),
                ));
            }
        } else if line.starts_with("#EXT-X-MAP:") {
            plan.map = attribute(line, "URI");
        } else if !line.starts_with('#') {
            plan.segments.push(line.to_string());
        }
    }
    if plan.segments.is_empty() {
        return Err(PluginError::new(
            "UNSUPPORTED",
            "播放清单里没有可下载的分片，请换一条线路后重试",
        ));
    }
    Ok(plan)
}

/// 读取 `NAME=value` 或 `NAME="value"` 形式的清单属性。
fn attribute(line: &str, name: &str) -> Option<String> {
    let marker = format!("{name}=");
    let start = line.find(&marker)? + marker.len();
    let rest = &line[start..];
    match rest.strip_prefix('"') {
        Some(quoted) => quoted.find('"').map(|end| quoted[..end].to_string()),
        None => {
            let end = rest.find(',').unwrap_or(rest.len());
            Some(rest[..end].trim().to_string())
        }
    }
}

/// `0x` 前缀的 16 字节 IV。
fn hex(value: &str) -> Option<Vec<u8>> {
    let digits = value.trim().trim_start_matches("0x").trim_start_matches("0X");
    if digits.len() != 32 || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    (0..16)
        .map(|i| u8::from_str_radix(&digits[i * 2..i * 2 + 2], 16).ok())
        .collect()
}

/// 清单没有显式 IV 时，HLS 规定用媒体序号作为 IV。
fn sequence_iv(sequence: u64) -> Vec<u8> {
    let mut iv = vec![0u8; 16];
    iv[8..].copy_from_slice(&sequence.to_be_bytes());
    iv
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_key_map_and_segments() {
        let plan = parse(
            "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-KEY:METHOD=AES-128,URI=\"http://local/1\",IV=0x8b6dc87e9374e63fcb0dca62c176bd16\n#EXT-X-MAP:URI=\"http://local/2\"\n#EXTINF:5,\nhttp://local/3\n#EXTINF:5,\nhttp://local/4\n#EXT-X-ENDLIST",
        )
        .unwrap();
        assert_eq!(plan.sequence, 7);
        assert_eq!(plan.key.as_deref(), Some("http://local/1"));
        assert_eq!(plan.map.as_deref(), Some("http://local/2"));
        assert_eq!(plan.segments.len(), 2);
        assert_eq!(
            plan.iv.unwrap(),
            vec![0x8b, 0x6d, 0xc8, 0x7e, 0x93, 0x74, 0xe6, 0x3f, 0xcb, 0x0d, 0xca, 0x62, 0xc1, 0x76, 0xbd, 0x16]
        );
    }

    #[test]
    fn rejects_byte_range_and_picks_variant() {
        assert!(parse("#EXTM3U\n#EXT-X-BYTERANGE:10@0\n#EXTINF:5,\na.ts").is_err());
        assert_eq!(
            variant("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=10\nhttp://local/1\n#EXT-X-STREAM-INF:BANDWIDTH=20\nhttp://local/3"),
            Some("http://local/1".into())
        );
        assert_eq!(variant("#EXTM3U\n#EXTINF:5,\nhttp://local/1"), None);
    }
}
