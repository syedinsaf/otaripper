use anyhow::{Context, bail};
use console::Style;
use indicatif::{ProgressBar, ProgressStyle};
use rayon::prelude::*;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

const CACHE_SIZE: u64 = 256 * 1024; // 256KB head/tail ZIP pre-fetch
const MISS_CACHE_SIZE: u64 = 256 * 1024; // 256KB sliding read-ahead on cache misses

// global bandwidth tracker (shows exactly how much data we saved the user)
pub static NETWORK_BYTES_READ: AtomicUsize = AtomicUsize::new(0);

// thread safe dynamic UI controller
pub static GLOBAL_NETWORK_STATUS: OnceLock<ProgressBar> = OnceLock::new();
// Used as a flag, not a true count, only the 0→1 and >0→0 transitions update the UI
static OFFLINE_THREADS: AtomicUsize = AtomicUsize::new(0);

pub fn build_http_client() -> anyhow::Result<reqwest::blocking::Client> {
    let builder = reqwest::blocking::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .pool_max_idle_per_host(32)
        .tcp_nodelay(true)
        .tcp_keepalive(std::time::Duration::from_secs(5))
        .user_agent(concat!("otaripper/", env!("CARGO_PKG_VERSION")));

    #[cfg(not(target_os = "android"))]
    let builder = {
        let is_android = std::path::Path::new("/system/build.prop").exists();
        let has_resolv_conf = std::path::Path::new("/etc/resolv.conf").exists();
        let is_windows = cfg!(target_os = "windows");
        let use_hickory = !is_android && (has_resolv_conf || is_windows);
        builder.hickory_dns(use_hickory)
    };

    // reqwest 0.13 defaults to rustls-platform-verifier, which on Android expects
    // a JVM-side initializer that doesn't exist in standalone native CLI usage.
    // Use the bundled Mozilla root store on Android so HTTPS works everywhere.
    #[cfg(target_os = "android")]
    let builder = {
        let certs = webpki_root_certs::TLS_SERVER_ROOT_CERTS
            .iter()
            .filter_map(|der| reqwest::Certificate::from_der(der.as_ref()).ok());
        builder.tls_certs_only(certs)
    };

    builder.build().context("Failed to build HTTP client")
}

pub fn set_network_offline(msg: &str) {
    if let Some(pb) = GLOBAL_NETWORK_STATUS.get() {
        let style = ProgressStyle::with_template("\n{prefix:.cyan.bold} {msg}").unwrap();
        pb.set_style(style);
        pb.set_message(msg.to_string());
        pb.reset_eta();
    }
}

pub fn set_network_online() {
    if let Some(pb) = GLOBAL_NETWORK_STATUS.get() {
        let style = ProgressStyle::with_template(
            "\n{prefix:.cyan.bold} {bytes}/{total_bytes} ({bytes_per_sec}, ETA: {eta})",
        )
        .unwrap();
        pb.set_style(style);
        pb.set_message("");
        pb.reset_eta();
    }
}

fn mark_offline(msg: &str) {
    let count = OFFLINE_THREADS.fetch_add(1, Ordering::SeqCst);
    if count == 0 {
        let styled = Style::new().bold().yellow().apply_to(msg).to_string();
        set_network_offline(&styled);
    }
}

/// Message shown while retrying a failed request. Distinguishes DNS resolution
/// failures from generic connection loss so the user sees an actionable hint.
fn offline_message(err: &reqwest::Error) -> &'static str {
    if err.is_dns() {
        "DNS resolution failed, checking network..."
    } else {
        "connection lost, waiting to resume..."
    }
}

/// pulls a specific partition chunk over HTTP with aggressive retries
/// Fakes the progress bar bytes so it matches the uncompressed disk writes (keeps UI smooth)
pub fn fetch_http_chunk(
    client: &reqwest::blocking::Client,
    url: &str,
    start: u64,
    size: usize,
    pb: &ProgressBar,
    total_dst_size: usize,
) -> anyhow::Result<Vec<u8>> {
    // prevent u64 underflow panic on 0 byte operations
    if size == 0 {
        return Ok(Vec::new());
    }
    let mut buf = vec![0u8; size];
    let ratio = total_dst_size as f64 / size as f64;

    // Parallel chunking For heavy payloads, we split the single HTTP request into
    // multiple 8MB parallel Range requests to saturate the bandwidth!
    let part_size = 8 * 1024 * 1024;

    if size > part_size {
        let results: Vec<anyhow::Result<()>> = buf
            .par_chunks_mut(part_size)
            .enumerate()
            .map(|(i, chunk_slice)| {
                let chunk_start = start + (i * part_size) as u64;
                let chunk_end = chunk_start + chunk_slice.len() as u64 - 1;
                fetch_range_with_retries(
                    client,
                    url,
                    chunk_start,
                    chunk_end,
                    chunk_slice,
                    pb,
                    ratio,
                )
            })
            .collect();

        for res in results {
            res?;
        }
    } else {
        // normal fast path for smaller operations where the overhead of parallelism isn't worth it
        fetch_range_with_retries(
            client,
            url,
            start,
            start + size as u64 - 1,
            &mut buf,
            pb,
            ratio,
        )?;
    }

    Ok(buf)
}

/// Public wrapper around [`fetch_range_with_retries`] for callers outside this
/// module (e.g. the factory nested-archive tail scan).
pub fn fetch_range_with_retries_public(
    client: &reqwest::blocking::Client,
    url: &str,
    start: u64,
    end: u64,
    buf: &mut [u8],
    pb: &ProgressBar,
    ratio: f64,
) -> anyhow::Result<()> {
    fetch_range_with_retries(client, url, start, end, buf, pb, ratio)
}

fn fetch_range_with_retries(
    client: &reqwest::blocking::Client,
    url: &str,
    start: u64,
    end: u64,
    buf: &mut [u8],
    pb: &ProgressBar,
    ratio: f64,
) -> anyhow::Result<()> {
    let size = buf.len();
    let mut total_read = 0;
    let mut ui_reported = 0u64;
    // no retry cap, means loops until done or Ctrl+C, backoff starts at 500ms and tops out at 3s
    let mut backoff_ms = 500;

    while total_read < size {
        let req_start = start + total_read as u64;

        match client
            .get(url)
            .header("Range", format!("bytes={}-{}", req_start, end))
            .send()
        {
            Ok(mut resp) => {
                // Check if the server returns 200 OK, it ignored our Range request
                // and is trying to send the entire ROM, Bail gracefully!
                if resp.status() == reqwest::StatusCode::OK {
                    bail!(
                        "The remote server does not support HTTP Range requests, Streaming is impossible!"
                    );
                } else if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
                    // 429 rate limit, back off and retry
                    mark_offline("server is busy, pausing for a few seconds...");
                    backoff_ms = 500;
                    std::thread::sleep(std::time::Duration::from_secs(3));
                    continue;
                } else if !resp.status().is_success() {
                    bail!("Server rejected range request: {}", resp.status());
                } else {
                    if let Some(cl) = resp.content_length()
                        && cl > (size - total_read) as u64
                    {
                        bail!(
                            "Rogue server sent more data than requested, Aborting to prevent memory corruption!"
                        );
                    }

                    backoff_ms = 500;
                    if OFFLINE_THREADS.load(Ordering::Relaxed) != 0
                        && OFFLINE_THREADS.swap(0, Ordering::AcqRel) > 0
                    {
                        set_network_online();
                    }

                    let mut pending_net = 0usize;
                    let flush_stats = |pending: &mut usize, total: usize, reported: &mut u64| {
                        if *pending > 0 {
                            let n = *pending;
                            *pending = 0;
                            NETWORK_BYTES_READ.fetch_add(n, Ordering::Relaxed);
                            if let Some(monitor) = GLOBAL_NETWORK_STATUS.get() {
                                monitor.inc(n as u64);
                            }
                            let expected = (total as f64 * ratio) as u64;
                            let diff = expected.saturating_sub(*reported);
                            if diff > 0 {
                                pb.inc(diff);
                                *reported += diff;
                            }
                        }
                    };

                    while total_read < size {
                        let n = match resp.read(&mut buf[total_read..]) {
                            Ok(0) => break, // EOF
                            Ok(n) => n,
                            Err(_) => {
                                flush_stats(&mut pending_net, total_read, &mut ui_reported);
                                mark_offline("connection lost, waiting to resume...");
                                break;
                            }
                        };

                        total_read += n;
                        pending_net += n;

                        if pending_net >= 64 * 1024 {
                            flush_stats(&mut pending_net, total_read, &mut ui_reported);
                        }
                    }

                    flush_stats(&mut pending_net, total_read, &mut ui_reported);

                    // If EOF occurred before filling buf, drain check to ensure server isn't oversized
                    if total_read == size {
                        let mut extra = [0u8; 1];
                        if let Ok(n) = resp.read(&mut extra)
                            && n > 0
                        {
                            bail!(
                                "Rogue server sent more data than requested, Aborting to prevent memory corruption!"
                            );
                        }
                    }
                }
            }
            Err(e) => {
                mark_offline(offline_message(&e));
            }
        }

        if total_read < size {
            std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
            backoff_ms = (backoff_ms * 2).min(3_000); // cap offline sleep to 3s for fast reconnects
        }
    }
    Ok(())
}

fn parse_total_length(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get("Content-Range")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split('/').next_back())
        .and_then(|v| v.parse::<u64>().ok())
        .or_else(|| {
            headers
                .get("Content-Length")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
        })
}

/// Instant-start HTTP reader that pre-fetches the head and tail of the remote ZIP
/// in minimal round trips and maintains a keep-alive-friendly sliding cache on misses.
pub struct CachingHttpReader {
    client: reqwest::blocking::Client,
    url: String,
    length: u64,
    pos: u64,
    head_buf: Vec<u8>,
    tail_buf: Vec<u8>,
    tail_start: u64,
    miss_buf: Vec<u8>,
    miss_start: u64,
    miss_cache_size: u64,
}

impl CachingHttpReader {
    pub fn length(&self) -> u64 {
        self.length
    }

    /// Override the read-ahead window used for cache misses.
    ///
    /// Larger windows reduce the number of HTTP Range requests when streaming
    /// nested archives sequentially, at the cost of fetching extra bytes on
    /// isolated seeks.
    pub fn set_miss_cache_size(&mut self, size: u64) {
        self.miss_cache_size = size.max(1);
    }

    pub fn new(
        client: reqwest::blocking::Client,
        url: &str,
        pb: &ProgressBar,
    ) -> anyhow::Result<Self> {
        pb.set_message("Connecting & fetching headers...");

        // Request 0..CACHE_SIZE-1 in the very first GET to retrieve both total file length
        // (from Content-Range) and head_buf in 1 RTT instead of 2 sequential requests.
        let mut head_buf = Vec::new();
        let mut length = 0u64;
        let mut backoff_ms = 500u64;

        loop {
            let req_start = head_buf.len() as u64;
            match client
                .get(url)
                .header("Range", format!("bytes={}-{}", req_start, CACHE_SIZE - 1))
                .send()
            {
                Ok(mut resp) => {
                    if resp.status() == reqwest::StatusCode::OK {
                        bail!(
                            "The remote server does not support HTTP Range requests, Streaming is impossible!"
                        );
                    }
                    if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
                        pb.set_message("server is busy, pausing...");
                        std::thread::sleep(std::time::Duration::from_secs(3));
                        continue;
                    }
                    if !resp.status().is_success() {
                        bail!("Failed to access URL: {}", resp.status());
                    }

                    if length == 0 {
                        length = parse_total_length(resp.headers()).context(
                            "Server didn't return file size, can't seek this remote file.",
                        )?;
                        let head_size = CACHE_SIZE.min(length);
                        head_buf.reserve(head_size as usize);

                        // The declared total must equal what the two prefetch
                        // phases actually fetch. The old code summed two
                        // independently capped sizes (`2 * min(CACHE_SIZE, length)`),
                        // which overcounts whenever the file is shorter than the
                        // cap: the head and tail then cover the same bytes, so the
                        // bar was given a total it could never reach and stalled at
                        // 50% forever. The tail phase begins at
                        // `max(length - CACHE_SIZE, head_len)` -- mirroring
                        // tail_start below -- so its contribution is
                        // `length - tail_start`, and head+tail always sums to the
                        // real byte count without double-counting the overlap.
                        let prefetch_tail_start = length.saturating_sub(CACHE_SIZE).max(head_size);
                        pb.set_length(head_size + length.saturating_sub(prefetch_tail_start));
                        pb.set_style(
                            ProgressStyle::with_template("{spinner:.cyan.bold} {msg} [{bar:30.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec})")
                                .unwrap()
                                .progress_chars("=> "),
                        );
                        pb.set_message("Fetching headers...");
                    }

                    let target_head = CACHE_SIZE.min(length) as usize;
                    let mut chunk = [0u8; 64 * 1024];
                    loop {
                        match resp.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(n) => {
                                let take = n.min(target_head.saturating_sub(head_buf.len()));
                                head_buf.extend_from_slice(&chunk[..take]);
                                NETWORK_BYTES_READ.fetch_add(take, Ordering::Relaxed);
                                pb.inc(take as u64);
                                if head_buf.len() >= target_head {
                                    // Drain any remaining bytes if small file to keep connection alive
                                    let _ = io::copy(&mut resp, &mut io::sink());
                                    break;
                                }
                            }
                            Err(_) => {
                                pb.set_message(
                                    Style::new()
                                        .bold()
                                        .yellow()
                                        .apply_to("connection lost, waiting to resume...")
                                        .to_string(),
                                );
                                break;
                            }
                        }
                    }

                    if head_buf.len() >= target_head {
                        break;
                    }
                }
                Err(e) => {
                    pb.set_message(
                        Style::new()
                            .bold()
                            .yellow()
                            .apply_to(offline_message(&e))
                            .to_string(),
                    );
                }
            }

            std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
            backoff_ms = (backoff_ms * 2).min(3_000);
        }

        let tail_size = CACHE_SIZE.min(length);
        let tail_start = length.saturating_sub(tail_size).max(head_buf.len() as u64);

        pb.set_message("Fetching ZIP directory...");
        let expected_tail = (length - tail_start) as usize;
        let mut tail_buf = Vec::with_capacity(expected_tail);
        if expected_tail > 0 {
            let mut backoff_ms = 500u64;
            while tail_buf.len() < expected_tail {
                let req_start = tail_start + tail_buf.len() as u64;
                match client
                    .get(url)
                    .header("Range", format!("bytes={}-{}", req_start, length - 1))
                    .send()
                {
                    Ok(mut req) => {
                        if req.status() == reqwest::StatusCode::OK {
                            bail!(
                                "The remote server does not support HTTP Range requests, Streaming is impossible!"
                            );
                        } else if req.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
                            std::thread::sleep(std::time::Duration::from_secs(3));
                            continue;
                        } else if !req.status().is_success() {
                            bail!("Server rejected range request: {}", req.status());
                        } else {
                            pb.set_message("Fetching ZIP directory...");
                            let mut chunk = [0u8; 64 * 1024];
                            loop {
                                match req.read(&mut chunk) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        let take =
                                            n.min(expected_tail.saturating_sub(tail_buf.len()));
                                        tail_buf.extend_from_slice(&chunk[..take]);
                                        NETWORK_BYTES_READ.fetch_add(take, Ordering::Relaxed);
                                        pb.inc(take as u64);
                                        if tail_buf.len() >= expected_tail {
                                            break;
                                        }
                                    }
                                    Err(_) => {
                                        pb.set_message(
                                            Style::new()
                                                .bold()
                                                .yellow()
                                                .apply_to("connection lost, waiting to resume...")
                                                .to_string(),
                                        );
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        pb.set_message(
                            Style::new()
                                .bold()
                                .yellow()
                                .apply_to(offline_message(&e))
                                .to_string(),
                        );
                    }
                }
                if tail_buf.len() < expected_tail {
                    std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
                    backoff_ms = (backoff_ms * 2).min(3_000);
                }
            }
        }

        Ok(Self {
            client,
            url: url.to_string(),
            length,
            pos: 0,
            head_buf,
            tail_buf,
            tail_start,
            miss_buf: Vec::new(),
            miss_start: 0,
            miss_cache_size: MISS_CACHE_SIZE,
        })
    }
}

impl Read for CachingHttpReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.length || buf.is_empty() {
            return Ok(0);
        }

        // Head cache hit (full or prefix)
        if self.pos < self.head_buf.len() as u64 {
            let p = self.pos as usize;
            let avail = (self.head_buf.len() - p).min(buf.len());
            buf[..avail].copy_from_slice(&self.head_buf[p..p + avail]);
            self.pos += avail as u64;
            return Ok(avail);
        }

        // Tail cache hit (full or prefix)
        if self.pos >= self.tail_start && self.pos < self.length {
            let offset = (self.pos - self.tail_start) as usize;
            if offset < self.tail_buf.len() {
                let avail = (self.tail_buf.len() - offset).min(buf.len());
                buf[..avail].copy_from_slice(&self.tail_buf[offset..offset + avail]);
                self.pos += avail as u64;
                return Ok(avail);
            }
        }

        // Sliding miss cache hit
        let miss_end = self.miss_start + self.miss_buf.len() as u64;
        if self.pos >= self.miss_start && self.pos < miss_end {
            let offset = (self.pos - self.miss_start) as usize;
            let avail = (self.miss_buf.len() - offset).min(buf.len());
            buf[..avail].copy_from_slice(&self.miss_buf[offset..offset + avail]);
            self.pos += avail as u64;
            return Ok(avail);
        }

        // Cache miss --> fetch a sliding window and drain the response completely to EOF
        // so the underlying HTTP/1.1 connection stays alive in the pool.
        let remaining_in_file = self.length - self.pos;
        let fetch_len = (buf.len() as u64)
            .max(self.miss_cache_size)
            .min(remaining_in_file) as usize;
        let fetch_end = self.pos + fetch_len as u64 - 1;

        self.miss_buf.resize(fetch_len, 0);
        let noop_pb = ProgressBar::hidden();
        fetch_range_with_retries(
            &self.client,
            &self.url,
            self.pos,
            fetch_end,
            &mut self.miss_buf,
            &noop_pb,
            1.0,
        )
        .map_err(io::Error::other)?;
        self.miss_start = self.pos;

        let avail = fetch_len.min(buf.len());
        buf[..avail].copy_from_slice(&self.miss_buf[..avail]);
        self.pos += avail as u64;
        Ok(avail)
    }
}

impl Seek for CachingHttpReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let new_pos = match pos {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::End(p) => self.length as i128 + p as i128,
            SeekFrom::Current(p) => self.pos as i128 + p as i128,
        };

        if new_pos < 0 || new_pos > u64::MAX as i128 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid seek position (offset out of bounds or negative)",
            ));
        }

        self.pos = new_pos as u64;
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_caching_http_reader_seek() {
        let mut reader = CachingHttpReader {
            client: reqwest::blocking::Client::new(),
            url: "http://localhost/test.zip".to_string(),
            length: 1000,
            pos: 100,
            head_buf: vec![],
            tail_buf: vec![],
            tail_start: 1000,
            miss_buf: vec![],
            miss_start: 0,
            miss_cache_size: MISS_CACHE_SIZE,
        };

        // SeekFrom::Start
        assert_eq!(reader.seek(SeekFrom::Start(500)).unwrap(), 500);

        // SeekFrom::Current
        assert_eq!(reader.seek(SeekFrom::Current(50)).unwrap(), 550);

        // SeekFrom::End
        assert_eq!(reader.seek(SeekFrom::End(-100)).unwrap(), 900);

        // Invalid negative seek
        assert!(reader.seek(SeekFrom::End(-2000)).is_err());
        assert!(reader.seek(SeekFrom::Current(-5000)).is_err());
    }
}
