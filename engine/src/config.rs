use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use crate::i18n::{Lang, Msg};

/// An address or network (`TRUSTED_PROXIES`) whose forwarding headers count with
/// `TRUST_PROXY=true`, besides this computer (a reverse proxy in its own container).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProxyNet {
    net: std::net::IpAddr,
    prefix: u8,
}

impl ProxyNet {
    /// `1.2.3.4`, `10.0.0.0/8`, `fd00::/8`; IPv4-mapped IPv6 counts as IPv4.
    pub fn parse(raw: &str) -> Option<Self> {
        let (addr, prefix) = match raw.split_once('/') {
            Some((a, p)) => (a, Some(p.parse::<u8>().ok()?)),
            None => (raw, None),
        };
        let addr = addr
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .ok()?
            .to_canonical();
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = prefix.unwrap_or(max);
        (prefix <= max).then_some(Self { net: addr, prefix })
    }

    pub fn contains(&self, ip: std::net::IpAddr) -> bool {
        match (self.net, ip.to_canonical()) {
            (std::net::IpAddr::V4(n), std::net::IpAddr::V4(a)) => {
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(self.prefix))
                    .unwrap_or(0);
                u32::from(n) & mask == u32::from(a) & mask
            }
            (std::net::IpAddr::V6(n), std::net::IpAddr::V6(a)) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.prefix))
                    .unwrap_or(0);
                u128::from(n) & mask == u128::from(a) & mask
            }
            _ => false,
        }
    }
}

/// `TRUSTED_PROXIES`: entries separated by commas, semicolons or spaces; `Err` names the first
/// entry that is not an address or network.
pub fn parse_proxy_list(raw: &str) -> Result<Vec<ProxyNet>, String> {
    raw.split([',', ';', ' ', '\t'])
        .filter(|e| !e.is_empty())
        .map(|e| ProxyNet::parse(e).ok_or_else(|| e.to_string()))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoEncoder {
    Libx264,
    H264Nvenc,
    H264Qsv,
    H264Amf,
    /// VA-API (Linux: Intel, AMD and others through Mesa / the Intel media driver).
    H264Vaapi,
}

/// The VA-API render node used when neither `VAAPI_DEVICE` nor the app setting names one.
pub const DEFAULT_VAAPI_DEVICE: &str = "/dev/dri/renderD128";

impl VideoEncoder {
    /// A graphics card encoder (NVIDIA, Intel, AMD, VA-API): converting costs the computer little.
    pub fn is_gpu(self) -> bool {
        !matches!(self, Self::Libx264)
    }

    pub const ALL: [VideoEncoder; 5] = [
        VideoEncoder::Libx264,
        VideoEncoder::H264Nvenc,
        VideoEncoder::H264Qsv,
        VideoEncoder::H264Amf,
        VideoEncoder::H264Vaapi,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            VideoEncoder::Libx264 => "libx264",
            VideoEncoder::H264Nvenc => "h264_nvenc",
            VideoEncoder::H264Qsv => "h264_qsv",
            VideoEncoder::H264Amf => "h264_amf",
            VideoEncoder::H264Vaapi => "h264_vaapi",
        }
    }

    pub(crate) fn parse(name: &str) -> Option<VideoEncoder> {
        Self::ALL.into_iter().find(|e| e.as_str() == name)
    }
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub port: u16,
    pub host: String,
    pub admin_password: String,
    pub session_secret: String,
    pub public_url: String,
    pub data_dir: PathBuf,
    pub ffmpeg_path: PathBuf,
    pub ffprobe_path: PathBuf,
    pub ytdlp_path: PathBuf,
    pub ytdlp_js_runtime: Option<String>,
    pub video_encoder: VideoEncoder,
    /// The VA-API render node (`VAAPI_DEVICE`, default [`DEFAULT_VAAPI_DEVICE`]).
    pub vaapi_device: String,
    pub trust_cloudflare: bool,
    pub trust_proxy: bool,
    /// `TRUSTED_PROXIES`: proxy peers trusted besides this computer (with `TRUST_PROXY`).
    pub trusted_proxies: Vec<ProxyNet>,
    pub ytdlp_cookies: Option<PathBuf>,
    pub pixeldrain_api_key: Option<String>,
    pub media_dirs: Vec<PathBuf>,
    pub font_file: PathBuf,
    pub segment_seconds: u32,
    pub window_size: usize,
    /// The app's language (`LANGUAGE` of the headless server, default English).
    pub language: Lang,
    /// The OBS input (headless: on only with `OBS_STREAM_KEY`).
    pub obs: crate::obs::ObsConfig,
}

/// The `LANGUAGE` of the environment, English when it is missing or unknown (for messages
/// printed before the configuration is valid).
pub fn env_language(env: &HashMap<String, String>) -> Lang {
    trimmed(env, "LANGUAGE")
        .and_then(Lang::parse)
        .unwrap_or_default()
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{}", .0)]
    Invalid(Msg),
}

impl ConfigError {
    /// Why, for a person.
    pub fn message(&self) -> Msg {
        match self {
            Self::Invalid(msg) => msg.clone(),
        }
    }
}

/// Zmienna środowiskowa po przycięciu; pusta wartość traktowana jak brak.
fn trimmed<'a>(env: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    env.get(key).map(|v| v.trim()).filter(|v| !v.is_empty())
}

fn flag(env: &HashMap<String, String>, key: &str) -> bool {
    env.get(key).is_some_and(|v| {
        matches!(
            v.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "tak"
        )
    })
}

/// Where DejaVu Sans lives on common Linux systems (Debian, Ubuntu and Raspberry Pi OS first:
/// `fonts-dejavu-core`; then Fedora, Arch, openSUSE, Alpine and a manual install).
const LINUX_FONTS: [&str; 6] = [
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/DejaVuSans.ttf",
    "/usr/share/fonts/dejavu/DejaVuSans.ttf",
    "/usr/local/share/fonts/DejaVuSans.ttf",
];

/// The font of the slates when `FONT_FILE` is not set: Arial on Windows; elsewhere the first
/// DejaVu Sans found (the Debian path when there is none, so the error names a known package).
pub(crate) fn default_font(windows: bool) -> &'static str {
    pick_font(windows, |p| Path::new(p).is_file())
}

fn pick_font(windows: bool, exists: impl Fn(&str) -> bool) -> &'static str {
    if windows {
        return "C:/Windows/Fonts/arial.ttf";
    }
    LINUX_FONTS
        .into_iter()
        .find(|p| exists(p))
        .unwrap_or(LINUX_FONTS[0])
}

fn random_secret() -> Result<String, ConfigError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|e| ConfigError::Invalid(Msg::error("config_session_secret").arg("detail", e)))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

pub fn load_config(
    env: &HashMap<String, String>,
    root: &Path,
    windows: bool,
) -> Result<AppConfig, ConfigError> {
    let admin_password = trimmed(env, "ADMIN_PASSWORD")
        .ok_or_else(|| ConfigError::Invalid(Msg::error("config_admin_password_missing")))?;
    if admin_password == "zmien-mnie" || admin_password.encode_utf16().count() < 8 {
        return Err(ConfigError::Invalid(Msg::error(
            "config_admin_password_weak",
        )));
    }

    let encoder_name = trimmed(env, "VIDEO_ENCODER").unwrap_or("libx264");
    let video_encoder = VideoEncoder::parse(encoder_name).ok_or_else(|| {
        let allowed: Vec<&str> = VideoEncoder::ALL.iter().map(|e| e.as_str()).collect();
        ConfigError::Invalid(
            Msg::error("config_unknown_encoder")
                .arg("value", encoder_name)
                .arg("allowed", allowed.join(", ")),
        )
    })?;

    let language = match trimmed(env, "LANGUAGE") {
        None => Lang::En,
        Some(raw) => Lang::parse(raw).ok_or_else(|| {
            let allowed: Vec<&str> = Lang::ALL.iter().map(|l| l.as_str()).collect();
            ConfigError::Invalid(
                Msg::error("config_unknown_language")
                    .arg("value", raw)
                    .arg("allowed", allowed.join(", ")),
            )
        })?,
    };

    let exe = if windows { ".exe" } else { "" };
    let bin_dir = root.join("bin");

    let port = match env.get("PORT") {
        None => 8080,
        Some(raw) => raw
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|p| *p > 0)
            .ok_or_else(|| {
                ConfigError::Invalid(Msg::error("config_invalid_port").arg("value", raw))
            })?,
    };

    let session_secret = match trimmed(env, "SESSION_SECRET") {
        Some(s) => s.to_string(),
        None => random_secret()?,
    };

    let trusted_proxies =
        parse_proxy_list(trimmed(env, "TRUSTED_PROXIES").unwrap_or("")).map_err(|bad| {
            ConfigError::Invalid(Msg::error("config_invalid_trusted_proxies").arg("value", bad))
        })?;

    let tool_path = |key: &str, name: &str| -> PathBuf {
        trimmed(env, key)
            .map(PathBuf::from)
            .unwrap_or_else(|| bin_dir.join(format!("{name}{exe}")))
    };

    Ok(AppConfig {
        port,
        host: trimmed(env, "HOST").unwrap_or("0.0.0.0").to_string(),
        admin_password: admin_password.to_string(),
        session_secret,
        public_url: trimmed(env, "PUBLIC_URL")
            .unwrap_or("")
            .trim_end_matches('/')
            .to_string(),
        data_dir: root.join(trimmed(env, "DATA_DIR").unwrap_or("data")),
        ffmpeg_path: tool_path("FFMPEG_PATH", "ffmpeg"),
        ffprobe_path: tool_path("FFPROBE_PATH", "ffprobe"),
        ytdlp_path: tool_path("YTDLP_PATH", "yt-dlp"),
        ytdlp_js_runtime: trimmed(env, "YTDLP_JS_RUNTIME").map(str::to_string),
        video_encoder,
        vaapi_device: trimmed(env, "VAAPI_DEVICE")
            .unwrap_or(DEFAULT_VAAPI_DEVICE)
            .to_string(),
        trust_cloudflare: flag(env, "TRUST_CLOUDFLARE"),
        trust_proxy: flag(env, "TRUST_PROXY"),
        trusted_proxies,
        ytdlp_cookies: trimmed(env, "YTDLP_COOKIES").map(PathBuf::from),
        pixeldrain_api_key: trimmed(env, "PIXELDRAIN_API_KEY").map(str::to_string),
        media_dirs: env
            .get("MEDIA_DIRS")
            .map(|v| v.as_str())
            .unwrap_or("")
            .split(';')
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
            .collect(),
        font_file: PathBuf::from(trimmed(env, "FONT_FILE").unwrap_or(default_font(windows))),
        segment_seconds: crate::pipeline::SEGMENT_S,
        window_size: crate::pipeline::WINDOW_SEGMENTS,
        language,
        obs: obs_from_env(env),
    })
}

/// `OBS_STREAM_KEY` (at least 16 characters) switches the OBS input on; `OBS_PORT` (default
/// 1935), `OBS_LAN` (listen on every address), `OBS_PRIORITY` (default on).
fn obs_from_env(env: &HashMap<String, String>) -> crate::obs::ObsConfig {
    let key = trimmed(env, "OBS_STREAM_KEY")
        .unwrap_or_default()
        .to_string();
    crate::obs::ObsConfig {
        enabled: key.chars().count() >= 16,
        port: trimmed(env, "OBS_PORT")
            .and_then(|p| p.parse().ok())
            .filter(|p| *p > 0)
            .unwrap_or(crate::obs::DEFAULT_PORT),
        key,
        lan: flag(env, "OBS_LAN"),
        priority: env
            .get("OBS_PRIORITY")
            .is_none_or(|_| flag(env, "OBS_PRIORITY")),
    }
}

/// Czyta plik .env, także zapisany przez Notatnik lub PowerShell ze znacznikiem BOM.
/// Niepoprawny UTF-8 jest zamieniany znakiem zastępczym (jak w Node), bez paniki.
pub fn read_env_file(path: &Path) -> io::Result<Vec<(String, String)>> {
    let bytes = std::fs::read(path)?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    Ok(parse_env(text))
}

/// Parser .env zgodny z `util.parseEnv` z Node: komentarze `#`, `export`, wartości w
/// cudzysłowach (`"`, `'`, `` ` ``), w podwójnych `\n` oznacza nowy wiersz. Wartości bez
/// cudzysłowów są literalne (backslashe zostają). Późniejszy duplikat nadpisuje wcześniejszy.
fn parse_env(text: &str) -> Vec<(String, String)> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut out: Vec<(String, String)> = Vec::new();
    let mut pos = 0;

    while pos < text.len() {
        let line_end = text[pos..].find('\n').map_or(text.len(), |i| pos + i);
        let line_start = pos;
        let line = &text[line_start..line_end];
        pos = line_end + 1;

        let trimmed_line = line.trim();
        if trimmed_line.is_empty() || trimmed_line.starts_with('#') {
            continue;
        }
        let Some(eq) = line.find('=') else {
            continue;
        };
        let key = line[..eq].trim();
        let key = key
            .strip_prefix("export")
            .filter(|k| k.starts_with(char::is_whitespace))
            .map_or(key, str::trim_start);
        if key.is_empty() {
            continue;
        }

        let raw_value = &line[eq + 1..];
        let value_start = raw_value.trim_start();
        let value_offset = line_start + eq + 1 + (raw_value.len() - value_start.len());
        let quote = value_start
            .chars()
            .next()
            .filter(|c| matches!(c, '"' | '\'' | '`'));
        // Wartość w cudzysłowie może obejmować kilka wierszy.
        let quoted = quote.and_then(|q| {
            let body_start = value_offset + 1;
            text[body_start..]
                .find(q)
                .map(|i| (q, body_start, body_start + i))
        });

        let value = if let Some((q, body_start, body_end)) = quoted {
            pos = text[body_end..]
                .find('\n')
                .map_or(text.len(), |i| body_end + i + 1);
            let body = &text[body_start..body_end];
            if q == '"' {
                body.replace("\\n", "\n")
            } else {
                body.to_string()
            }
        } else {
            let cut = value_start.find('#').unwrap_or(value_start.len());
            value_start[..cut].trim().to_string()
        };

        let key = key.to_string();
        match out.iter_mut().find(|(k, _)| *k == key) {
            Some(entry) => entry.1 = value,
            None => out.push((key, value)),
        }
    }
    out
}

/// Dopisuje wartości z pliku, nie nadpisując zmiennych ustawionych już w środowisku.
pub fn apply_env(target: &mut HashMap<String, String>, values: Vec<(String, String)>) {
    for (k, v) in values {
        target.entry(k).or_insert(v);
    }
}

/// The variables the server reads: `process_env` (non-Unicode entries skipped) plus
/// `<root>/.env`, real environment variables winning (like `applyEnv` in TS).
pub fn merged_env(
    process_env: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    root: &Path,
) -> Result<HashMap<String, String>, Msg> {
    let mut env: HashMap<String, String> = process_env
        .into_iter()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect();
    let env_file = root.join(".env");
    if env_file.exists() {
        let values = read_env_file(&env_file).map_err(|e| {
            Msg::error("env_file_unreadable")
                .arg("path", env_file.display())
                .arg("detail", e)
        })?;
        apply_env(&mut env, values);
    }
    Ok(env)
}

/// `VRCINEMA_FAKE_RESOLVER` from the merged variables; an empty value counts as unset (in TS
/// `if (process.env.VRCINEMA_FAKE_RESOLVER)`).
pub fn fake_resolver_file(env: &HashMap<String, String>) -> Option<PathBuf> {
    env.get("VRCINEMA_FAKE_RESOLVER")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Katalog główny aplikacji: ten z `public/`, najpierw obok pliku wykonywalnego, potem cwd.
pub fn find_root(exe_dir: &Path, cwd: &Path) -> PathBuf {
    if exe_dir.join("public").is_dir() {
        exe_dir.to_path_buf()
    } else {
        cwd.to_path_buf()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn os_env(pairs: &[(&str, &str)]) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect()
    }

    #[test]
    fn the_default_font_is_the_first_dejavu_found_on_linux() {
        assert_eq!(pick_font(true, |_| false), "C:/Windows/Fonts/arial.ttf");
        // Fedora's place.
        assert_eq!(
            pick_font(false, |p| p.contains("dejavu-sans-fonts")),
            "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans.ttf"
        );
        // Arch's place.
        assert_eq!(
            pick_font(false, |p| p.contains("/TTF/")),
            "/usr/share/fonts/TTF/DejaVuSans.ttf"
        );
        // Several: Debian's wins.
        assert_eq!(pick_font(false, |_| true), LINUX_FONTS[0]);
        // None installed: the Debian path, so the error names a known place.
        assert_eq!(
            pick_font(false, |_| false),
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"
        );
    }

    #[test]
    fn fake_resolver_from_the_env_file_and_empty_means_unset() {
        let root = tempfile::tempdir().unwrap();
        // No .env: only the process environment counts.
        let merged = merged_env(os_env(&[("PORT", "1")]), root.path()).unwrap();
        assert_eq!(fake_resolver_file(&merged), None);
        let merged = merged_env(os_env(&[("VRCINEMA_FAKE_RESOLVER", "")]), root.path()).unwrap();
        assert_eq!(fake_resolver_file(&merged), None);
        let merged =
            merged_env(os_env(&[("VRCINEMA_FAKE_RESOLVER", "a.json")]), root.path()).unwrap();
        assert_eq!(fake_resolver_file(&merged), Some(PathBuf::from("a.json")));

        // Set only in .env: honoured, like TS (read after applyEnv).
        std::fs::write(
            root.path().join(".env"),
            "VRCINEMA_FAKE_RESOLVER=z-pliku.json\nPORT=8080\n",
        )
        .unwrap();
        let merged = merged_env(os_env(&[("PORT", "1")]), root.path()).unwrap();
        assert_eq!(
            fake_resolver_file(&merged),
            Some(PathBuf::from("z-pliku.json"))
        );
        assert_eq!(merged["PORT"], "1");
        // A real (even empty) variable wins over .env, and empty means unset.
        let merged = merged_env(os_env(&[("VRCINEMA_FAKE_RESOLVER", "")]), root.path()).unwrap();
        assert_eq!(fake_resolver_file(&merged), None);

        // An empty value in .env is unset too.
        std::fs::write(root.path().join(".env"), "VRCINEMA_FAKE_RESOLVER=\n").unwrap();
        let merged = merged_env(os_env(&[]), root.path()).unwrap();
        assert_eq!(fake_resolver_file(&merged), None);
    }

    fn err_text(r: Result<AppConfig, ConfigError>) -> String {
        r.expect_err("oczekiwano błędu").to_string()
    }

    fn root() -> PathBuf {
        PathBuf::from("/proj")
    }

    #[test]
    fn wymaga_admin_password() {
        let e = err_text(load_config(&env(&[]), &root(), false));
        assert!(e.contains("ADMIN_PASSWORD"));
        // sama spacja = brak
        let e = err_text(load_config(
            &env(&[("ADMIN_PASSWORD", "   ")]),
            &root(),
            false,
        ));
        assert!(e.contains("ADMIN_PASSWORD is missing"));
    }

    #[test]
    fn odrzuca_domyslne_i_zbyt_krotkie_haslo() {
        for pw in ["zmien-mnie", "abc"] {
            let e = err_text(load_config(&env(&[("ADMIN_PASSWORD", pw)]), &root(), false));
            assert!(e.contains("ADMIN_PASSWORD"), "{e}");
        }
        let e = err_text(load_config(
            &env(&[("ADMIN_PASSWORD", "abc")]),
            &root(),
            false,
        ));
        assert_eq!(
            e,
            "ADMIN_PASSWORD must be at least 8 characters and not the example \"zmien-mnie\"."
        );
    }

    #[test]
    fn language_is_english_unless_language_says_otherwise() {
        let c = load_config(&env(&[("ADMIN_PASSWORD", "haslo123")]), &root(), true).unwrap();
        assert_eq!(c.language, Lang::En);
        for (raw, lang) in [
            ("pl", Lang::Pl),
            (" DE ", Lang::De),
            ("ja", Lang::Ja),
            ("", Lang::En),
        ] {
            let c = load_config(
                &env(&[("ADMIN_PASSWORD", "haslo123"), ("LANGUAGE", raw)]),
                &root(),
                true,
            )
            .unwrap();
            assert_eq!(c.language, lang, "{raw:?}");
        }
        let e = err_text(load_config(
            &env(&[("ADMIN_PASSWORD", "haslo123"), ("LANGUAGE", "klingon")]),
            &root(),
            true,
        ));
        assert!(e.contains("LANGUAGE"), "{e}");
    }

    #[test]
    fn ustawia_wartosci_domyslne() {
        let c = load_config(&env(&[("ADMIN_PASSWORD", "haslo123")]), &root(), true).unwrap();
        assert_eq!(c.port, 8080);
        assert_eq!(c.host, "0.0.0.0");
        assert_eq!(c.segment_seconds, 1);
        assert_eq!(c.window_size, 40);
        assert_eq!(c.video_encoder, VideoEncoder::Libx264);
        assert!(!c.trust_cloudflare);
        assert!(!c.trust_proxy);
        assert_eq!(c.public_url, "");
        assert_eq!(c.data_dir, root().join("data"));
        assert_eq!(c.ffmpeg_path, root().join("bin").join("ffmpeg.exe"));
        assert_eq!(c.ffprobe_path, root().join("bin").join("ffprobe.exe"));
        assert_eq!(c.ytdlp_path, root().join("bin").join("yt-dlp.exe"));
        assert_eq!(c.ytdlp_js_runtime, None);
        assert_eq!(c.ytdlp_cookies, None);
        assert_eq!(c.pixeldrain_api_key, None);
        assert!(c.media_dirs.is_empty());
        assert_eq!(c.font_file, PathBuf::from("C:/Windows/Fonts/arial.ttf"));
        assert!(c.session_secret.len() >= 32);
    }

    #[test]
    fn losowy_sekret_sesji_jest_rozny_i_hex() {
        let e = env(&[("ADMIN_PASSWORD", "haslo123")]);
        let a = load_config(&e, &root(), false).unwrap().session_secret;
        let b = load_config(&e, &root(), false).unwrap().session_secret;
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
        let c = load_config(
            &env(&[("ADMIN_PASSWORD", "haslo123"), ("SESSION_SECRET", " moj ")]),
            &root(),
            false,
        )
        .unwrap();
        assert_eq!(c.session_secret, "moj");
    }

    #[test]
    fn na_linuksie_uzywa_nazw_bez_exe() {
        let c = load_config(&env(&[("ADMIN_PASSWORD", "haslo123")]), &root(), false).unwrap();
        assert_eq!(c.ffmpeg_path, root().join("bin").join("ffmpeg"));
        assert_eq!(c.ytdlp_path, root().join("bin").join("yt-dlp"));
        assert_eq!(
            c.font_file,
            PathBuf::from("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf")
        );
    }

    #[test]
    fn czyta_nadpisania_z_env() {
        let c = load_config(
            &env(&[
                ("ADMIN_PASSWORD", "haslo123"),
                ("PORT", "9000"),
                ("VIDEO_ENCODER", "h264_nvenc"),
                ("TRUST_CLOUDFLARE", "true"),
                ("TRUST_PROXY", " TAK "),
                ("FFMPEG_PATH", "/usr/bin/ffmpeg"),
                ("PUBLIC_URL", "https://tv.example.com/"),
                ("HOST", "127.0.0.1"),
                ("DATA_DIR", "/var/lib/mp4"),
                ("YTDLP_COOKIES", "/c/cookies.txt"),
                ("PIXELDRAIN_API_KEY", " klucz "),
                ("FONT_FILE", "/f.ttf"),
                ("YTDLP_JS_RUNTIME", "deno"),
            ]),
            &root(),
            false,
        )
        .unwrap();
        assert_eq!(c.port, 9000);
        assert_eq!(c.host, "127.0.0.1");
        assert_eq!(c.video_encoder, VideoEncoder::H264Nvenc);
        assert_eq!(c.video_encoder.as_str(), "h264_nvenc");
        assert!(c.trust_cloudflare);
        assert!(c.trust_proxy);
        assert_eq!(c.ffmpeg_path, PathBuf::from("/usr/bin/ffmpeg"));
        assert_eq!(c.public_url, "https://tv.example.com");
        assert_eq!(c.data_dir, PathBuf::from("/var/lib/mp4"));
        assert_eq!(c.ytdlp_cookies, Some(PathBuf::from("/c/cookies.txt")));
        assert_eq!(c.pixeldrain_api_key.as_deref(), Some("klucz"));
        assert_eq!(c.font_file, PathBuf::from("/f.ttf"));
        assert_eq!(c.ytdlp_js_runtime.as_deref(), Some("deno"));
    }

    #[test]
    fn public_url_obcina_wszystkie_koncowe_ukosniki() {
        let c = load_config(
            &env(&[
                ("ADMIN_PASSWORD", "haslo123"),
                ("PUBLIC_URL", " https://a.b// "),
            ]),
            &root(),
            false,
        )
        .unwrap();
        assert_eq!(c.public_url, "https://a.b");
    }

    #[test]
    fn ytdlp_js_runtime_puste_to_none() {
        for v in ["", "   "] {
            let c = load_config(
                &env(&[("ADMIN_PASSWORD", "haslo123"), ("YTDLP_JS_RUNTIME", v)]),
                &root(),
                false,
            )
            .unwrap();
            assert_eq!(c.ytdlp_js_runtime, None);
        }
        let c = load_config(
            &env(&[
                ("ADMIN_PASSWORD", "haslo123"),
                ("YTDLP_JS_RUNTIME", " node "),
            ]),
            &root(),
            false,
        )
        .unwrap();
        assert_eq!(c.ytdlp_js_runtime.as_deref(), Some("node"));
    }

    #[test]
    fn wszystkie_enkodery() {
        for (name, enc) in [
            ("libx264", VideoEncoder::Libx264),
            ("h264_nvenc", VideoEncoder::H264Nvenc),
            ("h264_qsv", VideoEncoder::H264Qsv),
            ("h264_amf", VideoEncoder::H264Amf),
            ("h264_vaapi", VideoEncoder::H264Vaapi),
        ] {
            let c = load_config(
                &env(&[("ADMIN_PASSWORD", "haslo123"), ("VIDEO_ENCODER", name)]),
                &root(),
                false,
            )
            .unwrap();
            assert_eq!(c.video_encoder, enc);
            assert_eq!(enc.as_str(), name);
        }
    }

    #[test]
    fn the_vaapi_device_defaults_to_the_first_render_node() {
        let c = load_config(&env(&[("ADMIN_PASSWORD", "haslo123")]), &root(), false).unwrap();
        assert_eq!(c.vaapi_device, "/dev/dri/renderD128");
        let c = load_config(
            &env(&[
                ("ADMIN_PASSWORD", "haslo123"),
                ("VAAPI_DEVICE", " /dev/dri/renderD129 "),
            ]),
            &root(),
            false,
        )
        .unwrap();
        assert_eq!(c.vaapi_device, "/dev/dri/renderD129");
    }

    #[test]
    fn media_dirs_rozdzielone_srednikami_domyslnie_puste() {
        let c = load_config(&env(&[("ADMIN_PASSWORD", "haslo123")]), &root(), true).unwrap();
        assert!(c.media_dirs.is_empty());
        let c = load_config(
            &env(&[
                ("ADMIN_PASSWORD", "haslo123"),
                ("MEDIA_DIRS", " D:/Filmy ; E:/Seriale;;"),
            ]),
            &root(),
            true,
        )
        .unwrap();
        assert_eq!(
            c.media_dirs,
            vec![PathBuf::from("D:/Filmy"), PathBuf::from("E:/Seriale")]
        );
    }

    #[test]
    fn odrzuca_nieznany_enkoder() {
        let e = err_text(load_config(
            &env(&[("ADMIN_PASSWORD", "haslo123"), ("VIDEO_ENCODER", "foo")]),
            &root(),
            false,
        ));
        assert!(e.contains("VIDEO_ENCODER"));
        assert_eq!(
            e,
            "Unknown VIDEO_ENCODER \"foo\". Allowed: libx264, h264_nvenc, h264_qsv, h264_amf, \
             h264_vaapi"
        );
    }

    #[test]
    fn errors_are_told_in_the_configured_language_english_by_default() {
        let bad = [("PORT", "abc"), ("ADMIN_PASSWORD", "haslo123")];
        let e = env(&bad);
        assert_eq!(env_language(&e), Lang::En);
        let err = load_config(&e, &root(), false).unwrap_err();
        assert_eq!(err.message().render(env_language(&e)), "Invalid PORT: abc");
        let with_pl = env(&[
            ("PORT", "abc"),
            ("ADMIN_PASSWORD", "haslo123"),
            ("LANGUAGE", "pl"),
        ]);
        let lang = env_language(&with_pl);
        assert_eq!(lang, Lang::Pl);
        let err = load_config(&with_pl, &root(), false).unwrap_err();
        assert_eq!(err.message().render(lang), "Niepoprawny PORT: abc");
        // An unknown LANGUAGE is English as well.
        assert_eq!(env_language(&env(&[("LANGUAGE", "xx")])), Lang::En);
    }

    #[test]
    fn odrzuca_niepoprawny_port() {
        for p in ["0", "65536", "abc", "-1", "1.5", ""] {
            let e = err_text(load_config(
                &env(&[("ADMIN_PASSWORD", "haslo123"), ("PORT", p)]),
                &root(),
                false,
            ));
            assert_eq!(e, format!("Invalid PORT: {p}"));
        }
        let c = load_config(
            &env(&[("ADMIN_PASSWORD", "haslo123"), ("PORT", "65535")]),
            &root(),
            false,
        )
        .unwrap();
        assert_eq!(c.port, 65535);
    }

    fn write_env(content: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".env");
        std::fs::write(&file, content).unwrap();
        (dir, file)
    }

    fn map(v: Vec<(String, String)>) -> HashMap<String, String> {
        v.into_iter().collect()
    }

    #[test]
    fn read_env_file_bom_i_crlf() {
        let (_d, f) = write_env(
            "\u{FEFF}ADMIN_PASSWORD=haslo123\r\nMEDIA_DIRS=D:\\Filmy;E:\\Seriale\r\n# komentarz\r\nPORT=9000\r\n"
                .as_bytes(),
        );
        let v = read_env_file(&f).unwrap();
        assert_eq!(v.len(), 3);
        assert_eq!(
            map(v),
            env(&[
                ("ADMIN_PASSWORD", "haslo123"),
                ("MEDIA_DIRS", "D:\\Filmy;E:\\Seriale"),
                ("PORT", "9000"),
            ])
        );
    }

    #[test]
    fn read_env_file_cudzyslowy_i_komentarze() {
        let (_d, f) = write_env(
            b"A=\"war tosc # nie komentarz\"\nB='jedn\\n'\nC=bez # komentarz\nexport D=eksport\nE=\"\"\nF = spacje \n\n  # wciety komentarz\nG=`tyl`\nH=\"a\\nb\"\n"
        );
        let m = map(read_env_file(&f).unwrap());
        assert_eq!(m["A"], "war tosc # nie komentarz");
        assert_eq!(m["B"], "jedn\\n");
        assert_eq!(m["C"], "bez");
        assert_eq!(m["D"], "eksport");
        assert_eq!(m["E"], "");
        assert_eq!(m["F"], "spacje");
        assert_eq!(m["G"], "tyl");
        assert_eq!(m["H"], "a\nb");
        assert_eq!(m.len(), 8);
    }

    #[test]
    fn read_env_file_zachowuje_backslashe_i_ostatni_duplikat_wygrywa() {
        let (_d, f) = write_env(b"MEDIA_DIRS=D:\\Filmy;E:\\Seriale\nPORT=1\nPORT=2\n");
        let v = read_env_file(&f).unwrap();
        assert_eq!(v.len(), 2);
        let m = map(v);
        assert_eq!(m["MEDIA_DIRS"], "D:\\Filmy;E:\\Seriale");
        assert_eq!(m["PORT"], "2");
    }

    #[test]
    fn read_env_file_nieistniejacy_plik_to_blad() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_env_file(&dir.path().join("brak")).is_err());
    }

    #[test]
    fn read_env_file_nie_panikuje_na_nieutf8() {
        let (_d, f) = write_env(b"A=\xff\xfe\nB=ok\n");
        let m = map(read_env_file(&f).unwrap());
        assert_eq!(m["B"], "ok");
    }

    #[test]
    fn apply_env_nie_nadpisuje() {
        let mut e = env(&[("PORT", "1")]);
        apply_env(
            &mut e,
            vec![
                ("PORT".into(), "2".into()),
                ("ADMIN_PASSWORD".into(), "x".into()),
            ],
        );
        assert_eq!(e, env(&[("PORT", "1"), ("ADMIN_PASSWORD", "x")]));
    }

    #[test]
    fn find_root_obok_exe_gdy_jest_public() {
        let exe = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir(exe.path().join("public")).unwrap();
        std::fs::create_dir(cwd.path().join("public")).unwrap();
        assert_eq!(find_root(exe.path(), cwd.path()), exe.path());
    }

    #[test]
    fn find_root_cwd_gdy_brak_public_przy_exe() {
        let exe = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        assert_eq!(find_root(exe.path(), cwd.path()), cwd.path());
        // plik o nazwie public to nie katalog
        std::fs::write(exe.path().join("public"), b"x").unwrap();
        assert_eq!(find_root(exe.path(), cwd.path()), cwd.path());
    }
}
