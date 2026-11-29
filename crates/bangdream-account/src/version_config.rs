//! Only public client metadata is persisted. No account or session data belongs here.
use crate::{
    apk::ClientVersion,
    import_support::{fail, import_error_summary, import_stage},
    ImportError,
};
use rand::{rngs::OsRng, RngCore};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

pub(crate) const DEFAULT_PATH: &str = "var/bangdream-account/client-version.json";
const EMBEDDED: &str = include_str!("../default-client-version.json");

#[derive(Clone)]
pub(crate) struct VersionConfig {
    path: PathBuf,
}
impl Default for VersionConfig {
    fn default() -> Self {
        Self::new(DEFAULT_PATH)
    }
}
impl VersionConfig {
    pub(crate) fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
    pub(crate) fn load(&self) -> Result<ClientVersion, ImportError> {
        let mut data = String::new();
        match File::open(&self.path) {
            Ok(file) => {
                tracing::info!(
                    config_source = "file",
                    "CN import client version configuration source selected"
                );
                file.take(4097).read_to_string(&mut data).map_err(|error| {
                    log_config_io_error("read", &error);
                    fail("无法读取国服客户端版本配置")
                })?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::info!(
                    config_source = "embedded",
                    "CN import client version configuration source selected"
                );
                data = EMBEDDED.to_owned();
            }
            Err(error) => {
                log_config_io_error("open", &error);
                return Err(fail("无法读取国服客户端版本配置"));
            }
        }
        if data.len() > 4096 {
            return Err(fail("国服客户端版本配置过大"));
        }
        let version: ClientVersion = serde_json::from_str(&data).map_err(|error| {
            tracing::warn!(line = error.line(), column = error.column(), category = ?error.classify(),
                "CN import client-version configuration JSON invalid");
            fail("国服客户端版本配置格式异常")
        })?;
        version.validate()?;
        Ok(version)
    }
    pub(crate) fn save(&self, version: &ClientVersion) -> Result<(), ImportError> {
        version.validate()?;
        let data = serde_json::to_vec_pretty(version).map_err(|_| fail("国服版本配置生成失败"))?;
        write_version_file(&self.path, &data).map_err(|(operation, error)| {
            log_config_io_error(operation, &error);
            if operation == "create_directory" {
                fail("无法保存国服默认版本配置，请检查配置目录的写入权限")
            } else {
                fail("无法保存国服默认版本配置，请检查配置文件的写入权限")
            }
        })
    }
    // APK discovery is only a fallback for configuration/preflight failure, before credentials are used.
    pub(crate) fn resolve<T>(
        &self,
        mut validate: impl FnMut(&ClientVersion) -> Result<T, ImportError>,
        discover: impl FnOnce() -> Result<ClientVersion, ImportError>,
    ) -> Result<(ClientVersion, T), ImportError> {
        if let Ok(version) = import_stage("version_config_load", || self.load()) {
            match validate(&version) {
                Ok(application) => return Ok((version, application)),
                Err(error) => tracing::warn!(error = %import_error_summary(&error),
                    "CN import version preflight failed; refreshing public client metadata"),
            }
        }
        let version = import_stage("client_metadata_discovery", || {
            let version = discover()?;
            version.validate()?;
            Ok(version)
        })?;
        let application = validate(&version)?;
        // Commit only verified metadata. An unsuccessful refresh must not replace a working default.
        import_stage("version_config_save", || self.save(&version))?;
        Ok((version, application))
    }
}

const JP_DEFAULT_PATH: &str = "var/bangdream-account/jp-client-version.json";

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct JpVersionConfig {
    path: PathBuf,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct JpVersionFile {
    client_version: String,
}

impl Default for JpVersionConfig {
    fn default() -> Self {
        Self::new(JP_DEFAULT_PATH)
    }
}

impl JpVersionConfig {
    pub(crate) fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub(crate) fn load(&self) -> Result<Option<String>, ImportError> {
        let file = match File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(jp_config_io_error("open", &error)),
        };
        let mut data = Vec::new();
        file.take(4097)
            .read_to_end(&mut data)
            .map_err(|error| jp_config_io_error("read", &error))?;
        if data.len() > 4096 {
            return Err(fail("日服客户端版本缓存过大"));
        }
        let version: JpVersionFile =
            serde_json::from_slice(&data).map_err(|_| fail("日服客户端版本缓存格式异常"))?;
        if !valid_jp_client_version(&version.client_version) {
            return Err(fail("日服客户端版本缓存格式异常"));
        }
        Ok(Some(version.client_version))
    }

    pub(crate) fn save(&self, version: &str) -> Result<(), ImportError> {
        if !valid_jp_client_version(version) {
            return Err(fail("日服客户端版本缓存格式异常"));
        }
        let data = serde_json::to_vec_pretty(&JpVersionFile {
            client_version: version.to_owned(),
        })
        .map_err(|_| fail("日服客户端版本缓存生成失败"))?;
        write_version_file(&self.path, &data)
            .map_err(|(operation, error)| jp_config_io_error(operation, &error))
    }
}

pub(crate) fn valid_jp_client_version(version: &str) -> bool {
    version.len() < 64
        && version.split('.').count() == 3
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

fn jp_config_io_error(operation: &'static str, error: &std::io::Error) -> ImportError {
    tracing::warn!(operation, error_kind = ?error.kind(), os_error = ?error.raw_os_error(),
        "JP import client-version cache I/O failed");
    fail("无法读写日服客户端版本缓存")
}

fn write_version_file(path: &Path, data: &[u8]) -> Result<(), (&'static str, std::io::Error)> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(|error| ("create_directory", error))?;
    let temp = parent.join(format!(".client-version-{:016x}.tmp", OsRng.next_u64()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|error| ("save", error))?;
    let result = (|| -> std::io::Result<()> {
        file.write_all(data)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temp);
        return Err(("save", error));
    }
    Ok(())
}

fn log_config_io_error(operation: &'static str, error: &std::io::Error) {
    tracing::warn!(operation, error_kind = ?error.kind(), os_error = ?error.raw_os_error(),
        "CN import client-version configuration I/O failed");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("cn-version-test-{:016x}", OsRng.next_u64()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn config(&self) -> VersionConfig {
            VersionConfig::new(self.0.join("client-version.json"))
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_file(self.0.join("client-version.json"));
            let _ = fs::remove_file(self.0.join("not-a-directory"));
            let _ = fs::remove_dir(&self.0);
        }
    }
    fn newer() -> ClientVersion {
        ClientVersion {
            client: "9.4.5".into(),
            code: "106".into(),
            unity: "2022.3.62f3c1".into(),
        }
    }
    #[test]
    fn embedded_config_works_without_apk_or_a_disk_write() {
        let f = Fixture::new();
        let config = f.config();
        let (version, ()) = config
            .resolve(|_| Ok(()), || panic!("APK should not be fetched"))
            .unwrap();
        assert_eq!(version.client, "9.4.4");
        assert_eq!(version.code, "105");
        assert!(!config.path.exists());
    }
    #[test]
    fn stale_config_refreshes_once_and_is_reused_after_restart() {
        let f = Fixture::new();
        let config = f.config();
        config.save(&config.load().unwrap()).unwrap();
        let calls = Cell::new(0);
        let (actual, ()) = config
            .resolve(
                |v| {
                    calls.set(calls.get() + 1);
                    if v == &newer() {
                        Ok(())
                    } else {
                        Err(fail("outdated"))
                    }
                },
                || Ok(newer()),
            )
            .unwrap();
        assert_eq!(actual, newer());
        assert_eq!(calls.get(), 2);
        assert_eq!(f.config().load().unwrap(), newer());
        f.config()
            .resolve(|_| Ok(()), || panic!("updated file must be preferred"))
            .unwrap();
        let saved = fs::read_to_string(&config.path).unwrap();
        let json: serde_json::Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(json.as_object().unwrap().len(), 3);
    }
    #[test]
    fn failed_refresh_keeps_previous_defaults() {
        let f = Fixture::new();
        let config = f.config();
        config.save(&config.load().unwrap()).unwrap();
        let before = fs::read(&config.path).unwrap();
        assert!(config
            .resolve::<()>(|_| Err(fail("maintenance")), || Ok(newer()))
            .is_err());
        assert_eq!(fs::read(&config.path).unwrap(), before);
        assert!(config
            .resolve::<()>(|_| Err(fail("outdated")), || Err(fail("APK unavailable")))
            .is_err());
        assert_eq!(fs::read(&config.path).unwrap(), before);
    }
    #[test]
    fn invalid_local_config_recovers_using_verified_metadata() {
        let f = Fixture::new();
        let config = f.config();
        fs::write(&config.path, b"invalid").unwrap();
        config.resolve(|_| Ok(()), || Ok(newer())).unwrap();
        assert_eq!(config.load().unwrap(), newer());
    }
    #[test]
    fn save_failure_does_not_return_an_unpersisted_default() {
        let f = Fixture::new();
        let parent = f.0.join("not-a-directory");
        fs::write(&parent, b"file").unwrap();
        let config = VersionConfig::new(parent.join("client-version.json"));
        assert!(config
            .resolve(
                |version| {
                    if version == &newer() {
                        Ok(())
                    } else {
                        Err(fail("outdated"))
                    }
                },
                || Ok(newer())
            )
            .is_err());
    }
}
