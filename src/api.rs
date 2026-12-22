use crate::{
    context::{RunContext, parallel_map},
    hashing::{Md5, parse},
    manifest::{Branch, Chunk, Download, Entry, Package, decode_entries, validate_entries},
    transfer::{self, Buffers, Resources},
};
use anyhow::{Context, Error, Result, ensure};
use reqwest::{StatusCode, Url, blocking::Client};
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    fs::File,
    io::{self, Read},
    time::Duration,
};

const API: &str = "https://sg-hyp-api.hoyoverse.com/hyp/hyp-connect/api/getGameBranches";
/// Manifests are small, so fetching them is limited by latency rather than bandwidth.
const MANIFEST_REQUESTS: usize = 16;
/// Seconds to wait before repeating a failed metadata request. Someone is waiting for the
/// answer, so a missing connection should be reported soon.
const METADATA_DELAYS: &[u64] = &[1, 2];
/// The same for game data. A long download has to outlast a router restart.
const CHUNK_DELAYS: &[u64] = &[1, 2, 4, 8, 15, 30, 30, 30, 30, 30, 30, 30];
/// Repeats for an answer that arrived but was wrong, which waiting is unlikely to fix.
const WRONG_ANSWER_RETRIES: usize = 2;
const BUILD: &str = "https://sg-public-api.hoyoverse.com/downloader/sophon_chunk/api/getBuild";

#[derive(Clone)]
pub struct Api {
    client: Client,
}

#[derive(Deserialize)]
struct Envelope<T> {
    retcode: i64,
    message: String,
    data: Option<T>,
}
#[derive(Deserialize)]
struct Branches {
    game_branches: Vec<GameBranch>,
}
#[derive(Deserialize)]
struct GameBranch {
    game: Game,
    main: Branch,
}
#[derive(Deserialize)]
struct Game {
    biz: String,
}
#[derive(Deserialize)]
pub struct Build {
    pub tag: String,
    pub manifests: Vec<Package>,
}

impl Api {
    pub fn new() -> Result<Self> {
        Ok(Self {
            client: Client::builder()
                .user_agent(concat!("zenless-updater/", env!("CARGO_PKG_VERSION")))
                .https_only(true)
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(15))
                // For the first answer and then for each read, not for a whole download, so
                // this only ends connections that have stopped sending anything.
                .timeout(Duration::from_secs(30))
                .build()?,
        })
    }

    fn json<T: DeserializeOwned>(&self, url: &str, query: &[(&str, &str)]) -> Result<T> {
        let envelope: Envelope<T> = retry(METADATA_DELAYS, || {
            let request = self.client.get(url).query(query);
            let body = read_bounded(request.send()?.error_for_status()?, 8 * 1024 * 1024, 0)?;
            serde_json::from_slice(&body).context("Invalid HoYo API response")
        })?;
        // A proper refusal, such as for an expired release, would only be repeated.
        ensure!(
            envelope.retcode == 0,
            "HoYo API error {}: {}",
            envelope.retcode,
            envelope.message
        );
        envelope.data.context("HoYo API response has no data")
    }

    /// The current Global release branch, without its file manifests.
    pub fn branch(&self) -> Result<Branch> {
        let branches: Branches = self.json(
            API,
            &[("launcher_id", "VYTpXlbWo8"), ("game_ids[]", "U5hbdsT9W7")],
        )?;
        let branch = branches
            .game_branches
            .into_iter()
            .find(|g| g.game.biz == "nap_global")
            .context("Official API has no Global ZZZ branch")?
            .main;
        ensure!(
            branch.name == "main",
            "Official API returned a non-release branch"
        );
        Ok(branch)
    }

    pub fn latest(&self) -> Result<(Branch, Build)> {
        let branch = self.branch()?;
        let build = self.build_at(&branch, &branch.tag)?;
        Ok((branch, build))
    }

    /// Older official layouts enable reuse even when chunks moved within a file.
    /// The service may have expired a release; callers must retain a safe fallback.
    pub fn build_at(&self, branch: &Branch, tag: &str) -> Result<Build> {
        let build: Build = self.json(
            BUILD,
            &[
                ("package_id", &branch.package_id),
                ("password", &branch.password),
                ("branch", &branch.name),
                ("tag", tag),
                ("plat_app", "ddxf6vlr1reo"),
            ],
        )?;
        ensure!(
            build.tag == tag,
            "Branch/build version disagreement; retry later"
        );
        Ok(build)
    }

    fn manifest(&self, package: &Package) -> Result<Vec<u8>> {
        let (download, meta) = (&package.manifest_download, &package.manifest);
        ensure!(
            meta.id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "Invalid manifest ID"
        );
        let compressed_size = meta.compressed_size.parse::<u64>()?;
        let decoded_size = meta.uncompressed_size.parse::<u64>()?;
        ensure!(
            compressed_size <= 64 * 1024 * 1024 && decoded_size <= 128 * 1024 * 1024,
            "Manifest exceeds safety limit"
        );
        let hash = parse(&meta.checksum).context("Invalid download checksum")?;
        let url = download_url(download, &meta.id)?;
        retry(METADATA_DELAYS, || {
            let response = self.client.get(url.clone()).send()?.error_for_status()?;
            ensure!(
                response.status() == StatusCode::OK,
                "Unexpected download status: {}",
                response.status()
            );
            let compressed = read_bounded(response, compressed_size, compressed_size)?;
            ensure!(
                compressed.len() as u64 == compressed_size,
                "Compressed download size mismatch"
            );
            let decoded = match download.compression {
                0 => compressed,
                1 => read_bounded(
                    zstd::stream::read::Decoder::with_buffer(compressed.as_slice())?,
                    decoded_size,
                    decoded_size,
                )?,
                _ => unreachable!(),
            };
            ensure!(
                decoded.len() as u64 == decoded_size,
                "Decompressed download size mismatch"
            );
            verify_hash(&decoded, &hash)?;
            Ok(decoded)
        })
        .with_context(|| format!("Downloading {}", meta.id))
    }

    /// Bounded, verified writes directly to the unpublished staging file. A retry
    /// overwrites the entire chunk, never accepting a speculative partial prefix.
    pub fn stream_chunk(
        &self,
        download: &Download,
        chunk: &Chunk,
        target: &File,
        resources: &Resources,
        buffers: &mut Buffers,
    ) -> Result<()> {
        let url = download_url(download, &chunk.name)?;
        retry(CHUNK_DELAYS, || {
            // Taken for each attempt, so that a waiting retry leaves it to others.
            let _memory = resources.transfer_memory(chunk, download.compression == 1)?;
            let response = self.client.get(url.clone()).send()?.error_for_status()?;
            ensure!(
                response.status() == StatusCode::OK,
                "Unexpected download status: {}",
                response.status()
            );
            if let Some(size) = response.content_length() {
                ensure!(
                    size == u64::from(chunk.size),
                    "Compressed download size mismatch"
                );
            }
            transfer::stream(
                response,
                chunk,
                download.compression,
                target,
                resources,
                buffers,
            )
        })
        .with_context(|| format!("Downloading {}", chunk.name))
    }

    /// Download every manifest, keeping each package association for repair selection.
    pub fn grouped_entries(&self, packages: Vec<Package>) -> Result<Vec<(Package, Vec<Entry>)>> {
        let groups = parallel_map(
            MANIFEST_REQUESTS,
            &packages,
            || (),
            |(), package| {
                decode_entries(self.manifest(package)?, &package.chunk_download)
                    .with_context(|| format!("Reading manifest {}", package.matching_field))
            },
        )?;
        Ok(packages.into_iter().zip(groups).collect())
    }

    pub fn entries(&self, packages: Vec<Package>) -> Result<(Vec<Package>, Vec<Entry>)> {
        let (packages, groups): (Vec<_>, Vec<_>) =
            self.grouped_entries(packages)?.into_iter().unzip();
        let mut entries: Vec<_> = groups.into_iter().flatten().collect();
        validate_entries(&mut entries)?;
        Ok((packages, entries))
    }
}

/// Repeat `attempt` until it succeeds, waiting the next of `delays` seconds each time.
fn retry<T>(delays: &[u64], mut attempt: impl FnMut() -> Result<T>) -> Result<T> {
    let run = RunContext::current();
    let mut failures = 0;
    loop {
        run.cancel.checkpoint()?;
        let error = match attempt() {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        if failures >= worthwhile_retries(&error).min(delays.len()) {
            return Err(error.context(format!("Failed after {} attempts", failures + 1)));
        }
        if failures == 1 {
            run.retry_notice.call_once(|| {
                notice!(
                    "A download keeps failing; still trying. Further notices are suppressed. ({error:#})"
                );
            });
        }
        run.cancel.wait(Duration::from_secs(delays[failures]))?;
        failures += 1;
    }
}

/// How many times a failed request deserves another attempt. A connection problem passes
/// with time, but a full disk or a missing file on the server does not.
fn worthwhile_retries(error: &Error) -> usize {
    for cause in error.chain() {
        let io = cause.downcast_ref::<io::Error>();
        // Errors while reading a response arrive wrapped, and hide the request's error.
        let request = io
            .and_then(io::Error::get_ref)
            .and_then(|inner| inner.downcast_ref::<reqwest::Error>())
            .or_else(|| cause.downcast_ref());
        if let Some(request) = request {
            let passing = request.status().is_none_or(|status| {
                status.is_server_error()
                    || [StatusCode::REQUEST_TIMEOUT, StatusCode::TOO_MANY_REQUESTS]
                        .contains(&status)
            });
            return if passing {
                usize::MAX
            } else {
                WRONG_ANSWER_RETRIES
            };
        }
        // Not from a request, so it comes from reading or writing local files.
        if io.is_some_and(|error| error.raw_os_error().is_some()) {
            return 0;
        }
    }
    WRONG_ANSWER_RETRIES
}

fn download_url(download: &Download, name: &str) -> Result<Url> {
    ensure!(
        download.encryption == 0,
        "Encrypted Sophon downloads are not supported"
    );
    ensure!(
        download.compression <= 1,
        "Unknown Sophon compression {}",
        download.compression
    );
    let mut url = Url::parse(&download.url_prefix)?;
    let host = url.host_str().context("CDN URL has no host")?;
    ensure!(
        url.scheme() == "https"
            && ["zenlesszonezero.com", "hoyoverse.com", "mihoyo.com"]
                .iter()
                .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}"))),
        "Non-official CDN URL refused"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none() && url.port().is_none(),
        "Invalid CDN authority"
    );
    url.path_segments_mut()
        .map_err(|()| anyhow::anyhow!("Invalid CDN URL"))?
        .pop_if_empty()
        .push(name);
    if !download.url_suffix.is_empty() {
        url.set_query(Some(&download.url_suffix));
    }
    Ok(url)
}

fn read_bounded(reader: impl Read, limit: u64, expected: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    // One spare byte lets an exact read reach the end without growing the buffer.
    bytes.try_reserve_exact(usize::try_from(expected)? + 1)?;
    let mut reader = reader.take(limit + 1);
    let mut buffer = [0; 16 * 1024];
    loop {
        // Checks for cancellation between reads, however slowly the data arrives.
        let count = transfer::fill(&mut reader, &mut buffer)?;
        if count == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    ensure!(
        bytes.len() as u64 <= limit,
        "Download exceeds declared size"
    );
    Ok(bytes)
}

fn verify_hash(bytes: &[u8], expected: &Md5) -> Result<()> {
    ensure!(md5::compute(bytes).0 == *expected, "MD5 mismatch");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Cancellation;

    #[test]
    fn cancellation_stops_the_next_metadata_request() {
        let api = Api::new().unwrap();
        let cancel = Cancellation::default();
        let context = RunContext::new(cancel.clone(), false);
        context.enter(|| {
            cancel.cancel();
            // An invalid URL keeps this test offline even if the guard regresses.
            let error = api.json::<()>("invalid URL", &[]).unwrap_err();
            assert!(error.to_string().contains("Interrupted"), "{error:#}");
        });
    }

    /// Answer one request with `response` on a local port, then close the connection.
    fn answer(response: &'static str) -> String {
        answers(vec![response], Duration::ZERO)
    }

    /// Answer one request with each of `responses`, sending a byte every `pace` if set.
    fn answers(responses: Vec<&'static str>, pace: Duration) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = stream.read(&mut [0; 4096]);
                let step = if pace.is_zero() { response.len() } else { 1 };
                for part in response.as_bytes().chunks(step.max(1)) {
                    if io::Write::write_all(&mut stream, part).is_err() {
                        break;
                    }
                    std::thread::sleep(pace);
                }
            }
        });
        format!("http://{address}/")
    }

    /// The real client accepts only HTTPS, which these local servers do not offer.
    fn local_api() -> Api {
        Api {
            client: Client::builder().no_proxy().build().unwrap(),
        }
    }

    #[test]
    fn a_garbled_answer_is_requested_again_but_a_refusal_is_not() {
        RunContext::new(Cancellation::default(), false).enter(|| {
            let garbled = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n<html>";
            let good = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"retcode\":0,\"message\":\"\",\"data\":7}";
            let url = answers(vec![garbled, good], Duration::ZERO);
            assert_eq!(local_api().json::<u8>(&url, &[]).unwrap(), 7);
            let refusal = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"retcode\":-5,\"message\":\"expired\",\"data\":null}";
            // A second request would fail differently, because only one is answered.
            let error = local_api().json::<u8>(&answer(refusal), &[]).unwrap_err();
            assert!(error.to_string().contains("-5: expired"), "{error:#}");
        });
    }

    #[test]
    fn cancelling_ends_a_response_that_trickles_in() {
        let cancel = Cancellation::default();
        RunContext::new(cancel.clone(), false).enter(|| {
            let slow = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"retcode\":0,\"message\":\"................................................................\",\"data\":7}";
            let url = answers(vec![slow], Duration::from_millis(20));
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(1_100));
                cancel.cancel();
            });
            let error = local_api().json::<u8>(&url, &[]).unwrap_err();
            assert!(error.to_string().contains("Interrupted"), "{error:#}");
        });
    }

    #[test]
    fn only_problems_that_can_pass_are_retried_for_long() {
        let client = Client::builder().no_proxy().build().unwrap();
        let run = RunContext::new(Cancellation::default(), false);
        let fetch = |url: &str| -> Result<Vec<u8>> {
            let response = client.get(url).send()?.error_for_status()?;
            run.enter(|| read_bounded(response, 100, 0))
        };
        let retries = |url: &str| worthwhile_retries(&fetch(url).unwrap_err());
        let cut_off = "HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\npartial";
        assert_eq!(retries(&answer(cut_off)), usize::MAX);
        assert_eq!(retries(&answer("")), usize::MAX);
        assert_eq!(retries(&answer("HTTP/1.1 503 Busy\r\n\r\n")), usize::MAX);
        let refused = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}/", listener.local_addr().unwrap())
        };
        assert_eq!(retries(&refused), usize::MAX);
        let missing = "HTTP/1.1 404 Not Found\r\n\r\n";
        assert_eq!(retries(&answer(missing)), WRONG_ANSWER_RETRIES);
        let corrupt = verify_hash(b"data", &[0; 16]).unwrap_err();
        assert_eq!(worthwhile_retries(&corrupt), WRONG_ANSWER_RETRIES);
        let full = Err::<(), _>(io::Error::from_raw_os_error(libc::ENOSPC))
            .context("Writing staged chunk")
            .unwrap_err();
        assert_eq!(worthwhile_retries(&full), 0);
    }

    #[test]
    fn a_retry_repeats_until_success_and_stops_when_cancelled() {
        let cancel = Cancellation::default();
        RunContext::new(cancel.clone(), false).enter(|| {
            let offline = || Error::new(io::Error::other(connection_error()));
            let mut attempts = 0;
            let result = retry(&[0; 5], || {
                attempts += 1;
                ensure!(attempts > 5, offline());
                Ok(attempts)
            });
            assert_eq!(result.unwrap(), 6);
            let mut attempts = 0;
            let error = retry::<()>(&[0; 5], || {
                attempts += 1;
                Err(offline())
            });
            assert_eq!(attempts, 6);
            assert!(format!("{:#}", error.unwrap_err()).contains("after 6 attempts"));
            // Cancelling must end a long wait at once.
            let started = std::time::Instant::now();
            let stop = cancel.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                stop.cancel();
            });
            let error = retry::<()>(&[60], || Err(offline())).unwrap_err();
            assert!(error.to_string().contains("Interrupted"), "{error:#}");
            assert!(started.elapsed() < Duration::from_secs(10));
        });
    }

    fn connection_error() -> reqwest::Error {
        let client = Client::builder().no_proxy().build().unwrap();
        client.get(answer("")).send().unwrap_err()
    }
}
