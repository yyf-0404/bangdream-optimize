use super::{
    aes_decrypt_iso10126_with, field_bytes_value, field_u64, load_card_episode_ids, parse_fields,
    suite_user_to_player_config, ImportError, PlayerConfig,
};
use crate::import_support::{
    admit_import, bounded_body, fail, import_error_summary, import_stage, log_transport_failure,
    logged_endpoint, ImportPermit, ImportRegion,
};
use crate::version_config::{valid_jp_client_version, JpVersionConfig};
use reqwest::{blocking::Client, header::HeaderMap};
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const BASE_URL: &str = "https://api.garupa.jp/api";
const APP_STORE_LOOKUP_URL: &str = "https://itunes.apple.com/jp/lookup";
const APP_STORE_BUNDLE_ID: &str = "jp.co.craftegg.band";
const UNITY_VERSION: &str = "2022.3.62f1";
const KEY: &[u8; 16] = b"mikumikulukaluka";
const IV: &[u8; 16] = b"lukalukamikumiku";

// Key the process cache by its configured file, so custom paths remain independent.
type ClientVersionCache = Mutex<Option<(JpVersionConfig, String)>>;
static CLIENT_VERSION_CACHE: ClientVersionCache = Mutex::new(None);

// UUID is a session credential. Keep it out of serialized results and diagnostics.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct JpUuidImportRequest {
    pub player_id: u64,
    pub uuid: String,
}

impl JpUuidImportRequest {
    pub fn validate(&self) -> Result<(), ImportError> {
        if self.player_id == 0 || self.player_id > i64::MAX as u64 {
            return Err(fail("请输入有效的日服玩家 ID"));
        }
        let bytes = self.uuid.as_bytes();
        if bytes.len() != 36
            || bytes.iter().enumerate().any(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    *b != b'-'
                } else {
                    !b.is_ascii_hexdigit()
                }
            })
        {
            return Err(fail("请输入有效的日服 UUID"));
        }
        Ok(())
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JpUuidImportResult {
    pub player: PlayerConfig,
    pub game_uid: u64,
    pub name: String,
    pub rank: u64,
}

pub struct JpUuidImporter {
    cards_dir: Option<PathBuf>,
    versions: JpVersionConfig,
}

impl JpUuidImporter {
    pub fn new(cards_dir: Option<PathBuf>) -> Self {
        Self {
            cards_dir,
            versions: JpVersionConfig::default(),
        }
    }

    pub fn with_version_config(mut self, path: impl Into<PathBuf>) -> Self {
        self.versions = JpVersionConfig::new(path);
        self
    }

    pub fn import(&self, request: JpUuidImportRequest) -> Result<JpUuidImportResult, ImportError> {
        self.import_inner(request, None)
    }

    /// Use a JP permit reserved before dispatching a blocking task.
    pub fn import_with_permit(
        &self,
        request: JpUuidImportRequest,
        permit: ImportPermit,
    ) -> Result<JpUuidImportResult, ImportError> {
        self.import_inner(request, Some(permit))
    }

    #[tracing::instrument(name = "account_import_worker", skip_all, fields(server = "jp"))]
    fn import_inner(
        &self,
        request: JpUuidImportRequest,
        permit: Option<ImportPermit>,
    ) -> Result<JpUuidImportResult, ImportError> {
        import_stage("request_validation", || request.validate())?;
        let _permit = admit_import(ImportRegion::Jp, permit)?;
        let client = import_stage("http_client_init", || {
            Client::builder()
                .timeout(Duration::from_secs(30))
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .build()
                .map_err(|error| {
                    log_transport_failure("http_client_init", error);
                    fail("无法初始化日服连接")
                })
        })?;
        import_with_transport(
            &CLIENT_VERSION_CACHE,
            &self.versions,
            || fetch_client_version(&client),
            |endpoint, headers, limit| read(&client, endpoint, headers, limit),
            request,
            |card_id| {
                self.cards_dir
                    .as_deref()
                    .and_then(|dir| load_card_episode_ids(dir, card_id))
            },
        )
    }
}

fn import_with_transport(
    version_cache: &ClientVersionCache,
    version_config: &JpVersionConfig,
    lookup_client_version: impl FnOnce() -> Result<String, ImportError>,
    mut read: impl FnMut(&str, HeaderMap, usize) -> Result<Vec<u8>, ImportError>,
    request: JpUuidImportRequest,
    episodes: impl FnMut(u64) -> Option<[u64; 2]>,
) -> Result<JpUuidImportResult, ImportError> {
    let cached_version = {
        let cache = version_cache.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .as_ref()
            .filter(|(config, _)| config == version_config)
            .map(|(_, version)| version.clone())
    }
    .or_else(|| {
        import_stage("version_config_load", || version_config.load())
            .ok()
            .flatten()
    });
    let cached_headers = match cached_version.as_deref() {
        Some(version) => application_headers(&mut read, &request, version)?,
        None => None,
    };
    let (version, headers) = match (cached_version, cached_headers) {
        (Some(version), Some(headers)) => (version, headers),
        (rejected, _) => {
            {
                let mut cache = version_cache.lock().unwrap_or_else(|e| e.into_inner());
                if cache
                    .as_ref()
                    .is_some_and(|(config, _)| config == version_config)
                {
                    *cache = None;
                }
            }
            let version = import_stage("client_version_lookup", lookup_client_version)?;
            let unavailable = || fail("日本 App Store 暂未提供可用的日服客户端版本，请稍后重试");
            if rejected.as_deref() == Some(version.as_str()) {
                return Err(unavailable());
            }
            let headers =
                application_headers(&mut read, &request, &version)?.ok_or_else(unavailable)?;
            // Save only verified metadata. A read-only cache does not block an import.
            let _ = import_stage("version_config_save", || version_config.save(&version));
            (version, headers)
        }
    };
    *version_cache.lock().unwrap_or_else(|e| e.into_inner()) =
        Some((version_config.clone(), version));
    let suite = import_stage("suite_fetch", || {
        read(
            &format!("/suite/user/{}", request.player_id),
            headers,
            32 * 1024 * 1024,
        )
    })?;
    let (name, rank) = import_stage("suite_identity", || {
        let root = parse_fields(&suite)?;
        let user =
            parse_fields(field_bytes_value(&root, 1).ok_or_else(|| fail("日服没有返回用户资料"))?)?;
        let registration =
            parse_fields(field_bytes_value(&user, 1).ok_or_else(|| fail("日服没有返回用户身份"))?)?;
        let data =
            parse_fields(field_bytes_value(&user, 2).ok_or_else(|| fail("日服没有返回用户等级"))?)?;
        if field_u64(&registration, 1) != Some(request.player_id)
            || field_u64(&data, 1) != Some(request.player_id)
        {
            return Err(fail("日服返回的玩家 ID 与输入不一致，已停止导入"));
        }
        Ok((
            text_field(&registration, 3).unwrap_or_default(),
            field_u64(&data, 2).unwrap_or_default(),
        ))
    })?;
    let player = import_stage("profile_parse", || {
        suite_user_to_player_config(request.player_id, &suite, episodes)
    })?;
    tracing::info!(
        cards = player.card_list.len(),
        area_items = player.area_item.len(),
        characters = player.character_bouns.len(),
        "JP account profile parsed"
    );
    Ok(JpUuidImportResult {
        player,
        game_uid: request.player_id,
        name,
        rank,
    })
}

fn application_headers(
    mut read: impl FnMut(&str, HeaderMap, usize) -> Result<Vec<u8>, ImportError>,
    request: &JpUuidImportRequest,
    client_version: &str,
) -> Result<Option<HeaderMap>, ImportError> {
    let mut headers = import_stage("request_headers", || {
        let mut headers = HeaderMap::new();
        for (key, value) in [
            (
                "user-agent",
                "UnityPlayer/2022.3.62f1 (UnityWebRequest/1.0, libcurl/8.10.1-DEV)",
            ),
            ("accept", "application/octet-stream"),
            ("content-type", "application/octet-stream"),
            ("x-clientversion", client_version),
            ("x-clientplatform", "Android"),
            ("x-unity-version", UNITY_VERSION),
        ] {
            headers.insert(key, value.parse().map_err(|_| fail("日服请求头格式异常"))?);
        }
        let mut signature = request
            .uuid
            .parse::<reqwest::header::HeaderValue>()
            .map_err(|_| fail("日服 UUID 格式异常"))?;
        signature.set_sensitive(true);
        headers.insert("x-signature", signature);
        Ok(headers)
    })?;
    import_stage("application_preflight", || {
        let application = match read("/application", headers.clone(), 1024 * 1024) {
            Ok(application) => application,
            Err(ImportError::HttpStatus {
                status: 412 | 426, ..
            }) => return Ok(None),
            Err(error) => return Err(error),
        };
        let application = parse_fields(&application)?;
        match text_field(&application, 4).as_deref() {
            Some("obsolete") => {
                tracing::info!(client_version, "JP import application version obsolete");
                return Ok(None);
            }
            Some("latest") => {}
            _ => return Err(fail("日服未返回可识别的客户端版本状态")),
        }
        let data = text_field(&application, 2).ok_or_else(|| fail("日服数据版本缺失"))?;
        let master = text_field(&application, 10).ok_or_else(|| fail("日服主数据版本缺失"))?;
        headers.insert(
            "x-dataversion",
            data.parse().map_err(|_| fail("日服数据版本格式异常"))?,
        );
        headers.insert(
            "x-masterdataversion",
            master.parse().map_err(|_| fail("日服主数据版本格式异常"))?,
        );
        tracing::info!(
            client_version,
            data_version_bytes = data.len(),
            master_version_bytes = master.len(),
            "JP import application versions accepted"
        );
        Ok(Some(headers))
    })
}

fn fetch_client_version(client: &Client) -> Result<String, ImportError> {
    // Apple's lookup response can be cached for a day under the same URL.
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .to_string();
    let response = client
        .get(APP_STORE_LOOKUP_URL)
        .query(&[("bundleId", APP_STORE_BUNDLE_ID), ("t", timestamp.as_str())])
        .header("accept", "application/json")
        .timeout(Duration::from_secs(10))
        .send()
        .map_err(|error| {
            log_transport_failure("jp_app_store_lookup", error);
            fail("无法查询日服客户端版本，请稍后重试")
        })?;
    if !response.status().is_success() {
        tracing::warn!(
            status = response.status().as_u16(),
            "JP App Store lookup rejected"
        );
        return Err(fail("日服 App Store 版本查询暂不可用，请稍后重试"));
    }
    app_store_client_version(&bounded_body(response, 1024 * 1024, "App Store")?)
}

fn app_store_client_version(body: &[u8]) -> Result<String, ImportError> {
    #[derive(Deserialize)]
    struct Lookup {
        results: Vec<Release>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Release {
        bundle_id: String,
        version: String,
    }

    let lookup: Lookup =
        serde_json::from_slice(body).map_err(|_| fail("日服 App Store 版本信息格式异常"))?;
    lookup
        .results
        .into_iter()
        .find(|release| release.bundle_id == APP_STORE_BUNDLE_ID)
        .map(|release| release.version)
        .filter(|version| valid_jp_client_version(version))
        .ok_or_else(|| fail("日本 App Store 未返回有效的日服客户端版本，请稍后重试"))
}

fn read(
    client: &Client,
    endpoint: &str,
    headers: HeaderMap,
    limit: usize,
) -> Result<Vec<u8>, ImportError> {
    let span = tracing::info_span!(
        "account_import_http",
        api = "game",
        endpoint = logged_endpoint(endpoint),
        method = "GET"
    );
    let _entered = span.enter();
    let started = Instant::now();
    tracing::info!(outcome = "started", "JP import upstream request");
    let response = client
        .get(format!("{BASE_URL}{endpoint}"))
        .headers(headers)
        .send()
        .map_err(|error| {
            log_transport_failure(endpoint, error);
            fail("连接日服超时或失败，请稍后重试")
        })?;
    let status = response.status().as_u16();
    if !response.status().is_success() {
        tracing::warn!(
            status,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "JP import HTTP request rejected"
        );
        return Err(game_http_error(endpoint, status));
    }
    let encrypted = bounded_body(response, limit, "日服")?;
    let plain = aes_decrypt_iso10126_with(&encrypted, KEY, IV).map_err(|error| {
        tracing::warn!(error = %import_error_summary(&error), encrypted_bytes = encrypted.len(), "JP import response decrypt failed");
        fail("日服返回的数据无法解密，请检查游戏版本")
    })?;
    tracing::info!(
        outcome = "completed",
        status,
        elapsed_ms = started.elapsed().as_millis() as u64,
        response_bytes = encrypted.len(),
        "JP import upstream request"
    );
    Ok(plain)
}

fn game_http_error(endpoint: &str, status: u16) -> ImportError {
    if endpoint == "/application" && matches!(status, 412 | 426) {
        return ImportError::HttpStatus {
            status,
            context: "日服客户端版本未通过预检".into(),
        };
    }
    fail(format!("日服接口返回 HTTP {status}"))
}

fn text_field(fields: &[super::ProtoField], number: u64) -> Option<String> {
    std::str::from_utf8(field_bytes_value(fields, number)?)
        .ok()
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{field_bytes, field_string, import_support::test_support::capture_logs};
    use rand::{rngs::OsRng, RngCore};
    use std::fs;

    const FIXTURE_UUID: &str = "00000000-0000-4000-8000-000000000001";

    fn integer(out: &mut Vec<u8>, field: u64, value: u64) {
        for mut value in [field << 3, value] {
            while value >= 128 {
                out.push((value as u8 & 127) | 128);
                value >>= 7;
            }
            out.push(value as u8);
        }
    }

    struct VersionFixture(PathBuf);

    impl VersionFixture {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("jp-version-test-{:016x}", OsRng.next_u64()));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> PathBuf {
            self.0.join("jp-client-version.json")
        }

        fn config(&self) -> JpVersionConfig {
            JpVersionConfig::new(self.path())
        }
    }

    impl Drop for VersionFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fixture(failure: &str) -> (Result<JpUuidImportResult, ImportError>, String, Vec<String>) {
        fixture_with_cache(&Mutex::new(None), &VersionFixture::new().config(), failure)
    }

    fn fixture_with_cache(
        cache: &ClientVersionCache,
        config: &JpVersionConfig,
        failure: &str,
    ) -> (Result<JpUuidImportResult, ImportError>, String, Vec<String>) {
        let mut calls = Vec::new();
        let (result, logs) = capture_logs(|| {
            import_with_transport(
                cache,
                config,
                || {
                    app_store_client_version(if failure == "client_version_lookup" {
                        br#"{"results":[]}"#
                    } else {
                        br#"{"results":[{"bundleId":"jp.co.craftegg.band","version":"11.2.3"}]}"#
                    })
                },
                |endpoint, headers, _| {
                    calls.push(endpoint.to_owned());
                    let version = &headers["x-clientversion"];
                    assert_eq!(headers["x-signature"], FIXTURE_UUID);
                    assert!(headers["x-signature"].is_sensitive());
                    let mut result = Vec::new();
                    if endpoint == "/application" {
                        assert!(!headers.contains_key("x-dataversion"));
                        assert!(!headers.contains_key("x-masterdataversion"));
                        if failure == "http_503" {
                            return Err(game_http_error(endpoint, 503));
                        }
                        if version == "11.2.2" {
                            let status = match failure {
                                "http_412" => Some(412),
                                "http_426" => Some(426),
                                _ => None,
                            };
                            if let Some(status) = status {
                                return Err(game_http_error(endpoint, status));
                            }
                            field_string(&mut result, 1, "11.2.2");
                            field_string(&mut result, 2, "11.2.2.20");
                            field_string(&mut result, 4, "obsolete");
                            field_string(&mut result, 10, "11.2.2.19");
                            return Ok(result);
                        }
                        assert_eq!(version, "11.2.3");
                        if failure != "application_preflight" {
                            field_string(&mut result, 2, "11.2.3.40");
                        }
                        field_string(&mut result, 4, "latest");
                        field_string(&mut result, 10, "11.2.3.39");
                    } else {
                        assert_eq!(endpoint, "/suite/user/42");
                        assert_eq!(version, "11.2.3");
                        assert_eq!(headers["x-dataversion"], "11.2.3.40");
                        assert_eq!(headers["x-masterdataversion"], "11.2.3.39");
                        if failure == "suite_fetch" {
                            return Err(fail("fixture suite unavailable"));
                        }
                        let mut registration = Vec::new();
                        integer(
                            &mut registration,
                            1,
                            if failure == "suite_identity" { 43 } else { 42 },
                        );
                        field_string(&mut registration, 3, "JP fixture player");
                        let mut data = Vec::new();
                        integer(&mut data, 1, 42);
                        integer(&mut data, 2, 7);
                        let mut user = Vec::new();
                        field_bytes(&mut user, 1, &registration);
                        field_bytes(&mut user, 2, &data);
                        field_bytes(&mut result, 1, &user);
                        let mut situation = Vec::new();
                        integer(&mut situation, 1, 42);
                        integer(&mut situation, 2, 3);
                        integer(&mut situation, 3, 40);
                        field_string(&mut situation, 7, "done");
                        field_string(&mut situation, 9, "after_training");
                        integer(&mut situation, 11, 2);
                        integer(&mut situation, 13, 1);
                        let mut entry = Vec::new();
                        integer(&mut entry, 1, 3);
                        field_bytes(&mut entry, 2, &situation);
                        let mut situations = Vec::new();
                        field_bytes(&mut situations, 1, &entry);
                        field_bytes(&mut result, 3, &situations);
                        if failure == "profile_parse" {
                            integer(&mut result, 3, 1);
                        }
                    }
                    Ok(result)
                },
                JpUuidImportRequest {
                    player_id: 42,
                    uuid: FIXTURE_UUID.into(),
                },
                |_| None,
            )
        });
        for secret in [FIXTURE_UUID, "JP fixture player", "/suite/user/42"] {
            assert!(!logs.contains(secret), "{logs}");
        }
        (result, logs, calls)
    }

    #[test]
    fn imports_own_profile_once_and_logs_only_stages_and_counts() {
        let (result, logs, calls) = fixture("");
        let result = result.unwrap();
        assert_eq!(result.game_uid, 42);
        assert_eq!(result.player.player_id, 42);
        assert_eq!(result.name, "JP fixture player");
        assert_eq!(result.rank, 7);
        let card = &result.player.card_list["3"];
        assert_eq!(card.level, 40);
        assert!(card.training);
        assert_eq!(card.skill_level, 2);
        assert_eq!(card.limit_break_rank, 1);
        assert_eq!(calls, ["/application", "/suite/user/42"]);
        assert!(!serde_json::to_string(&result)
            .unwrap()
            .contains(FIXTURE_UUID));
        for stage in [
            "client_version_lookup",
            "request_headers",
            "application_preflight",
            "suite_fetch",
            "suite_identity",
            "profile_parse",
        ] {
            assert!(logs.contains(stage), "{logs}");
        }
        assert!(logs.contains("cards=1"), "{logs}");
        assert!(logs.contains("elapsed_ms="), "{logs}");
        assert!(logs.contains("import_id=\"test-import\""), "{logs}");
    }

    #[test]
    fn failures_record_exact_stage_and_stop_without_retry_or_uuid_leaks() {
        for stage in [
            "client_version_lookup",
            "application_preflight",
            "suite_fetch",
            "suite_identity",
            "profile_parse",
        ] {
            let (result, logs, calls) = fixture(stage);
            assert!(result.is_err());
            let failure = logs
                .lines()
                .find(|line| line.contains("outcome=\"failed\""))
                .unwrap();
            assert!(failure.contains(stage), "{logs}");
            assert!(failure.contains("elapsed_ms="), "{logs}");
            assert!(failure.contains("import_id=\"test-import\""), "{logs}");
            assert_eq!(
                calls.len(),
                match stage {
                    "client_version_lookup" => 0,
                    "application_preflight" => 1,
                    _ => 2,
                }
            );
        }
    }

    #[test]
    fn persists_only_the_client_version_and_reuses_it_after_restart() {
        let f = VersionFixture::new();
        let (result, _, calls) = fixture_with_cache(&Mutex::new(None), &f.config(), "");
        assert!(result.is_ok());
        assert_eq!(calls, ["/application", "/suite/user/42"]);
        let written: serde_json::Value =
            serde_json::from_slice(&fs::read(f.path()).unwrap()).unwrap();
        assert_eq!(written, serde_json::json!({"clientVersion": "11.2.3"}));

        let (result, logs, calls) =
            fixture_with_cache(&Mutex::new(None), &f.config(), "client_version_lookup");
        assert!(result.is_ok());
        assert_eq!(calls, ["/application", "/suite/user/42"]);
        assert!(logs.contains("version_config_load"), "{logs}");
        assert!(!logs.contains("client_version_lookup"), "{logs}");
    }

    #[test]
    fn refreshes_rejected_cached_versions_and_reuses_the_replacement_without_lookup() {
        for rejection in ["obsolete", "http_412", "http_426"] {
            let f = VersionFixture::new();
            let config = f.config();
            config.save("11.2.2").unwrap();
            let cache = Mutex::new(None);
            let (result, logs, calls) = fixture_with_cache(&cache, &config, rejection);
            assert!(result.is_ok());
            assert_eq!(calls, ["/application", "/application", "/suite/user/42"]);
            assert!(logs.contains("client_version_lookup"), "{logs}");
            assert_eq!(f.config().load().unwrap().as_deref(), Some("11.2.3"));

            let (result, logs, calls) =
                fixture_with_cache(&cache, &config, "client_version_lookup");
            assert!(result.is_ok());
            assert_eq!(calls, ["/application", "/suite/user/42"]);
            assert!(!logs.contains("client_version_lookup"), "{logs}");
        }
    }

    #[test]
    fn failed_refresh_does_not_replace_the_previous_file() {
        let f = VersionFixture::new();
        let config = f.config();
        config.save("11.2.2").unwrap();
        let before = fs::read(f.path()).unwrap();
        for failure in ["client_version_lookup", "application_preflight", "http_503"] {
            let (result, logs, calls) = fixture_with_cache(&Mutex::new(None), &config, failure);
            assert!(result.is_err());
            assert!(!calls.iter().any(|endpoint| endpoint.starts_with("/suite")));
            assert_eq!(fs::read(f.path()).unwrap(), before);
            assert_eq!(
                logs.contains("client_version_lookup"),
                failure != "http_503"
            );
        }
    }

    #[test]
    fn repairs_an_invalid_cache_after_verification() {
        let f = VersionFixture::new();
        let config = f.config();
        fs::write(f.path(), br#"{"clientVersion":"not-a-version"}"#).unwrap();
        let (result, _, calls) = fixture_with_cache(&Mutex::new(None), &config, "");
        assert!(result.is_ok());
        assert_eq!(calls, ["/application", "/suite/user/42"]);
        assert_eq!(config.load().unwrap().as_deref(), Some("11.2.3"));
    }

    #[test]
    fn save_failure_keeps_the_verified_version_in_memory_for_this_path() {
        let f = VersionFixture::new();
        let config = f.config();
        fs::create_dir(f.path()).unwrap();
        let cache = Mutex::new(None);
        let (result, logs, _) = fixture_with_cache(&cache, &config, "");
        assert!(result.is_ok());
        assert!(
            logs.lines().any(|line| {
                line.contains("version_config_save") && line.contains("outcome=\"failed\"")
            }),
            "{logs}"
        );
        assert_eq!(
            fs::read_dir(&f.0).unwrap().count(),
            1,
            "no temporary cache left"
        );

        let (result, logs, calls) = fixture_with_cache(&cache, &config, "client_version_lookup");
        assert!(result.is_ok());
        assert_eq!(calls, ["/application", "/suite/user/42"]);
        assert!(!logs.contains("client_version_lookup"), "{logs}");

        let other = VersionFixture::new();
        let (result, logs, calls) =
            fixture_with_cache(&cache, &other.config(), "client_version_lookup");
        assert!(result.is_err());
        assert!(calls.is_empty());
        assert!(logs.contains("client_version_lookup"), "{logs}");
    }

    #[test]
    fn requires_valid_player_id_and_uuid() {
        let mut request = JpUuidImportRequest {
            player_id: 42,
            uuid: "00000000-0000-4000-8000-000000000001".into(),
        };
        assert!(request.validate().is_ok());
        request.player_id = 0;
        assert!(request.validate().is_err());
        request.player_id = 42;
        request.uuid = "not-a-uuid".into();
        assert!(request.validate().is_err());
    }
}
