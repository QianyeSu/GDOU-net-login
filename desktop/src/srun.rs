use crate::config::AppConfig;
use anyhow::{anyhow, bail, Context, Result};
use base64::alphabet::Alphabet;
use base64::engine::{Engine, GeneralPurpose, GeneralPurposeConfig};
use hmac::{Hmac, Mac};
use md5::Md5;
use regex::Regex;
use reqwest::redirect::Policy;
use reqwest::Url;
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use sha1::{Digest, Sha1};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
use std::process::Command;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

type HmacMd5 = Hmac<Md5>;

const BASE64_ALPHABET: &str = "LVoJPiCN2R8G90yg+hmFHuacZ1OWMnrsSTXkYpUq/3dlbfKwv6xztjI7DeBE45QA";
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
#[cfg(target_os = "windows")]
const DIAGNOSTIC_COMMAND_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Debug, Clone)]
pub struct SrunClient {
    config: AppConfig,
    http: reqwest::Client,
    probe: reqwest::Client,
    #[cfg(test)]
    test_user_ip: Option<IpAddr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortalOnlineStatus {
    Online,
    Offline,
    Unknown,
}

#[derive(Debug, Clone)]
pub struct OnlineStatusAssessment {
    pub status: PortalOnlineStatus,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct LoginState {
    #[serde(deserialize_with = "deserialize_lossy_string")]
    pub error: String,
    #[serde(default, deserialize_with = "deserialize_optional_ip")]
    pub online_ip: Option<IpAddr>,
    #[serde(default, deserialize_with = "deserialize_optional_lossy_string")]
    pub user_name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_lossy_string")]
    pub error_msg: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_lossy_string")]
    pub res: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ChallengeResponse {
    #[serde(default, deserialize_with = "deserialize_lossy_string")]
    challenge: String,
    #[serde(default, deserialize_with = "deserialize_lossy_string_default")]
    error: String,
    #[serde(default, deserialize_with = "deserialize_lossy_string_default")]
    error_msg: String,
}

#[derive(Debug, Clone, Deserialize)]
struct PortalResponse {
    #[serde(deserialize_with = "deserialize_lossy_string")]
    error: String,
    #[serde(default, deserialize_with = "deserialize_lossy_string_default")]
    error_msg: String,
    #[serde(default, deserialize_with = "deserialize_lossy_string_default")]
    res: String,
    #[serde(default, deserialize_with = "deserialize_optional_lossy_string")]
    ecode: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_lossy_string")]
    suc_msg: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct PortalProbe {
    pub portal_url: Option<String>,
    pub ac_id: Option<u32>,
    pub user_ip: Option<IpAddr>,
}

#[derive(Debug, Clone)]
pub struct PortalProbeTrace {
    pub target: String,
    pub status: Option<u16>,
    pub location: Option<String>,
    pub error: Option<String>,
    pub portal_url: Option<String>,
    pub ac_id: Option<u32>,
    pub user_ip: Option<IpAddr>,
    pub confirms_internet: bool,
}

#[derive(Debug, Clone, Default)]
pub struct NetworkDiagnostics {
    pub system_proxy: Option<String>,
    pub default_route: Option<RouteInfo>,
    pub portal_route: Option<RouteInfo>,
    pub tun_detected: bool,
}

#[derive(Debug, Clone)]
pub struct RouteInfo {
    pub interface: String,
    pub source: Option<IpAddr>,
    pub next_hop: Option<String>,
    pub virtual_route: bool,
}

impl SrunClient {
    pub fn new(mut config: AppConfig) -> Result<Self> {
        let mut http_builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .timeout(HTTP_TIMEOUT);
        let mut probe_builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .timeout(PROBE_TIMEOUT);

        let bind_ip = match config.bind_ip {
            Some(bind_ip) => match ensure_bind_ip_available(bind_ip) {
                Ok(()) => Some(bind_ip),
                Err(original_error) => {
                    if let Some(fallback) = fallback_bind_ip(bind_ip) {
                        tracing::warn!(
                            "configured bind IP {bind_ip} is unavailable; using current campus IP {fallback}"
                        );
                        config.bind_ip = Some(fallback);
                        Some(fallback)
                    } else {
                        bail!(
                            "configured bind IP {bind_ip} is unavailable and no current campus IPv4 \
                             address could be selected; automatic reconnect is paused until the \
                             network is restored or the login outlet is changed \
                             [bind_ip_fallback_unavailable]: {original_error:#}"
                        );
                    }
                }
            },
            None => None,
        };

        if let Some(bind_ip) = bind_ip {
            http_builder = http_builder.local_address(bind_ip);
            probe_builder = probe_builder.local_address(bind_ip);
        }

        let http = http_builder
            .build()
            .context("failed to build http client")?;
        let probe = probe_builder
            .build()
            .context("failed to build probe client")?;
        Ok(Self {
            config,
            http,
            probe,
            #[cfg(test)]
            test_user_ip: None,
        })
    }

    #[cfg(test)]
    fn new_for_test(
        mut config: AppConfig,
        server_addr: SocketAddr,
        user_ip: IpAddr,
    ) -> Result<Self> {
        config.bind_ip = None;
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .timeout(HTTP_TIMEOUT)
            .resolve("portal.test", server_addr)
            .build()
            .context("failed to build mock http client")?;
        let probe = reqwest::Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .timeout(PROBE_TIMEOUT)
            .resolve("portal.test", server_addr)
            .resolve("www.msftconnecttest.com", server_addr)
            .resolve("neverssl.com", server_addr)
            .build()
            .context("failed to build mock probe client")?;
        Ok(Self {
            config,
            http,
            probe,
            test_user_ip: Some(user_ip),
        })
    }

    pub async fn login(&self, password: &str) -> Result<String> {
        let detected = self.probe_portal_if_needed().await.unwrap_or_default();
        let state = self.get_login_state_with_probe(&detected).await.ok();
        if matches!(state.as_ref().map(|s| s.error.as_str()), Some("ok")) {
            return Ok("already online".to_string());
        }
        let (portal_url, ac_id, ip) = self.resolve_login_context(&detected).await?;
        let token = self.get_challenge_at(&portal_url, &ip, ac_id).await?;
        let hmd5 = hmac_md5_hex(password, &token)?;
        let encoded_info = fkbase64(xencode(
            &serde_json::json!({
                "username": self.config.username,
                "password": password,
                "ip": ip.to_string(),
                "acid": ac_id.to_string(),
                "enc_ver": "srun_bx1",
            })
            .to_string(),
            &token,
        ))?;
        let info = format!("{{SRBX1}}{encoded_info}");
        let chksum = sha1_hex(&format!(
            "{token}{username}{token}{hmd5}{token}{ac_id}{token}{ip}{token}{n}{token}{ty}{token}{info}",
            token = token,
            username = self.config.username,
            hmd5 = hmd5,
            ac_id = ac_id,
            ip = ip,
            n = self.config.n,
            ty = self.config.login_type,
            info = info
        ));
        let password_encoded = format!("{{MD5}}{}", hmd5);
        let ac_id_str = ac_id.to_string();
        let ip_str = ip.to_string();
        let n_str = self.config.n.to_string();
        let type_str = self.config.login_type.to_string();
        let ts = now_millis();
        let ts_str = ts.to_string();
        let callback = callback_name(ts);
        let params = [
            ("callback", callback.as_str()),
            ("action", "login"),
            ("username", self.config.username.as_str()),
            ("password", password_encoded.as_str()),
            ("os", self.config.os_name.as_str()),
            ("name", self.config.device_name.as_str()),
            ("double_stack", "0"),
            ("chksum", chksum.as_str()),
            ("info", info.as_str()),
            ("ac_id", ac_id_str.as_str()),
            ("ip", ip_str.as_str()),
            ("n", n_str.as_str()),
            ("type", type_str.as_str()),
            ("_", ts_str.as_str()),
        ];
        let url = format!("{}/cgi-bin/srun_portal", portal_url.trim_end_matches('/'));
        let raw = self
            .http
            .get(url)
            .query(&params)
            .send()
            .await
            .context("failed to send login request")?
            .text()
            .await
            .context("failed to read login response")?;

        debug_response("login", &raw);
        let parsed = parse_portal_response(&raw)?;
        if parsed.error != "ok" {
            bail!(format_portal_error(&parsed));
        }
        if !parsed.res.is_empty() {
            return Ok(parsed.res);
        }
        if let Some(msg) = parsed.suc_msg {
            return Ok(msg);
        }
        Ok(raw)
    }

    pub async fn logout(&self, _password: &str) -> Result<String> {
        let state = self.get_login_state().await.ok();
        if matches!(state.as_ref().map(|s| s.error.as_str()), Some("not_online")) {
            return Ok("already offline".to_string());
        }

        let ip = state.and_then(|state| state.online_ip).unwrap_or_else(|| {
            self.resolve_user_ip()
                .unwrap_or(IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)))
        });
        let ac_id = self.resolve_acid().await?;
        let ip_str = ip.to_string();
        let ac_id_str = ac_id.to_string();
        let ts = now_millis();
        let ts_str = ts.to_string();
        let callback = callback_name(ts);
        let params = [
            ("callback", callback.as_str()),
            ("action", "logout"),
            ("username", self.config.username.as_str()),
            ("ac_id", ac_id_str.as_str()),
            ("ip", ip_str.as_str()),
            ("os", self.config.os_name.as_str()),
            ("name", self.config.device_name.as_str()),
            ("_", ts_str.as_str()),
        ];
        let portal_url = self.resolve_portal_url().await?;
        let url = format!("{}/cgi-bin/srun_portal", portal_url.trim_end_matches('/'));
        let raw = self
            .http
            .get(url)
            .query(&params)
            .send()
            .await
            .context("failed to send logout request")?
            .text()
            .await
            .context("failed to read logout response")?;

        debug_response("logout", &raw);
        let parsed = parse_portal_response(&raw)?;
        if parsed.error != "ok" {
            bail!(format_portal_error(&parsed));
        }
        if parsed.error_msg == "0" || parsed.res == "0" {
            return Ok("logout ok".to_string());
        }
        if !parsed.error_msg.is_empty() {
            return Ok(parsed.error_msg);
        }
        if !parsed.res.is_empty() {
            return Ok(parsed.res);
        }
        Ok(raw)
    }

    pub async fn probe_online_status(&self) -> Result<PortalOnlineStatus> {
        let state = self.get_login_state().await?;
        let status = match state.error.trim().to_ascii_lowercase().as_str() {
            "ok" => PortalOnlineStatus::Online,
            "not_online" | "notonline" | "offline" => PortalOnlineStatus::Offline,
            _ => PortalOnlineStatus::Unknown,
        };
        Ok(status)
    }

    pub async fn assess_online_status(&self) -> OnlineStatusAssessment {
        match self.probe_online_status().await {
            Ok(PortalOnlineStatus::Online) => OnlineStatusAssessment {
                status: PortalOnlineStatus::Online,
                detail: None,
            },
            Ok(PortalOnlineStatus::Offline) => OnlineStatusAssessment {
                status: PortalOnlineStatus::Offline,
                detail: None,
            },
            Ok(PortalOnlineStatus::Unknown) => {
                let internet_online = self.probe_internet_online().await;
                OnlineStatusAssessment {
                    status: if internet_online {
                        PortalOnlineStatus::Online
                    } else {
                        PortalOnlineStatus::Offline
                    },
                    detail: Some(if internet_online {
                        "Portal 状态无法判定，但外网探测正常".to_string()
                    } else {
                        "Portal 状态无法判定，且外网探测未通过".to_string()
                    }),
                }
            }
            Err(err) => {
                let internet_online = self.probe_internet_online().await;
                OnlineStatusAssessment {
                    status: if internet_online {
                        PortalOnlineStatus::Online
                    } else {
                        PortalOnlineStatus::Offline
                    },
                    detail: Some(if internet_online {
                        format!("Portal 状态接口失败，但外网探测正常：{err:#}")
                    } else {
                        format!("Portal 状态接口失败，且外网探测未通过：{err:#}")
                    }),
                }
            }
        }
    }

    async fn probe_internet_online(&self) -> bool {
        for target in self.online_probe_targets() {
            let (_, trace) = self.probe_target(&target).await;
            if trace.confirms_internet {
                return true;
            }
        }
        false
    }

    pub async fn query_acid(&self) -> Result<Option<u32>> {
        if let Some(ac_id) = self.config.ac_id {
            return Ok(Some(ac_id));
        }
        Ok(self.probe_portal().await?.ac_id)
    }

    pub async fn diagnose_challenge(&self) -> Result<String> {
        let detected = self.probe_portal_if_needed().await.unwrap_or_default();
        let (portal_url, ac_id, ip) = self.resolve_login_context(&detected).await?;
        let token = self.get_challenge_at(&portal_url, &ip, ac_id).await?;
        Ok(format!(
            "challenge ok: portal={portal_url}, ac_id={ac_id}, ip={ip}, token_len={}",
            token.len()
        ))
    }

    pub fn network_diagnostics(&self) -> NetworkDiagnostics {
        NetworkDiagnostics {
            system_proxy: system_proxy_status(),
            default_route: route_to("8.8.8.8"),
            portal_route: self.portal_host().and_then(|host| route_to(&host)),
            tun_detected: tun_detected(),
        }
    }

    pub async fn probe_portal(&self) -> Result<PortalProbe> {
        self.probe_portal_fast().await
    }

    pub async fn probe_portal_detailed(&self) -> Result<(PortalProbe, Vec<PortalProbeTrace>)> {
        self.probe_portal_fast_detailed().await
    }

    async fn probe_portal_fast(&self) -> Result<PortalProbe> {
        let (detected, _) = self.probe_portal_fast_detailed().await?;
        Ok(detected)
    }

    async fn probe_portal_fast_detailed(&self) -> Result<(PortalProbe, Vec<PortalProbeTrace>)> {
        let mut detected = PortalProbe::default();
        let srun_targets = self.srun_probe_targets();
        let srun_probes = srun_targets
            .iter()
            .map(|target| self.probe_srun_target(target));
        let srun_results = futures_util::future::join_all(srun_probes).await;
        let mut traces = Vec::with_capacity(srun_results.len());
        for (probe, trace) in srun_results {
            traces.push(trace);
            merge_probe(&mut detected, probe);
            if probe_has_identity(&detected) {
                return Ok((detected, traces));
            }
        }

        let targets = self.portal_probe_targets();
        for target in targets {
            let (probe, trace) = self.probe_target(&target).await;
            traces.push(trace);
            merge_probe(&mut detected, probe);
            if probe_has_identity(&detected) {
                return Ok((detected, traces));
            }
        }

        Ok((detected, traces))
    }

    fn portal_probe_targets(&self) -> Vec<String> {
        let mut targets = Vec::new();
        push_unique_target(&mut targets, self.config.probe_url.trim());
        for target in [
            "http://192.168.0.1/",
            "http://www.msftconnecttest.com/connecttest.txt",
            "http://neverssl.com/",
        ] {
            push_unique_target(&mut targets, target);
        }
        targets
    }

    fn online_probe_targets(&self) -> Vec<String> {
        let mut targets = Vec::new();
        push_unique_target(&mut targets, self.config.probe_url.trim());
        push_unique_target(
            &mut targets,
            "http://www.msftconnecttest.com/connecttest.txt",
        );
        push_unique_target(&mut targets, "http://neverssl.com/");
        targets
    }

    fn srun_probe_targets(&self) -> Vec<String> {
        let mut origins = Vec::new();
        if let Some(origin) = configured_origin(&self.config.portal_url) {
            push_unique_target(&mut origins, &origin);
        }
        if let Some(IpAddr::V4(ip)) = self.config.user_ip {
            for origin in candidate_origins_from_ip(ip) {
                push_unique_target(&mut origins, &origin);
            }
        }
        if let Ok(IpAddr::V4(ip)) = self.local_ip() {
            for origin in candidate_origins_from_ip(ip) {
                push_unique_target(&mut origins, &origin);
            }
        }

        let mut targets = Vec::new();
        for origin in origins {
            let origin = origin.trim_end_matches('/');
            push_unique_target(&mut targets, &format!("{origin}/cgi-bin/rad_user_info"));
            push_unique_target(&mut targets, &format!("{origin}/index_17.html"));
            push_unique_target(&mut targets, &format!("{origin}/index_17"));
            push_unique_target(
                &mut targets,
                &format!("{origin}/srun_portal_success?ac_id=17&theme=pro"),
            );
        }
        targets
    }

    async fn probe_target(&self, target: &str) -> (PortalProbe, PortalProbeTrace) {
        let mut trace = PortalProbeTrace {
            target: target.to_string(),
            status: None,
            location: None,
            error: None,
            portal_url: None,
            ac_id: None,
            user_ip: None,
            confirms_internet: false,
        };
        if let Err(err) = validate_request_url(target, UrlPurpose::Probe) {
            trace.error = Some(format!("{err:#}"));
            return (PortalProbe::default(), trace);
        }
        let resp = match self.probe.get(target).send().await {
            Ok(resp) => resp,
            Err(err) => {
                tracing::debug!("portal probe failed for {target}: {err:#}");
                trace.error = Some(format!("{err:#}"));
                return (PortalProbe::default(), trace);
            }
        };

        trace.status = Some(resp.status().as_u16());
        let response_url = resp.url().clone();
        let mut detected = PortalProbe::default();
        if let Some(location) = resp.headers().get(reqwest::header::LOCATION) {
            if let Ok(loc) = location.to_str() {
                let resolved = response_url
                    .join(loc)
                    .map(|url| url.to_string())
                    .unwrap_or_else(|_| loc.to_string());
                trace.location = Some(resolved.clone());
                merge_probe_text(&mut detected, &resolved);
            }
        }

        let body = resp.text().await.unwrap_or_default();
        merge_probe_text(&mut detected, &body);
        if detected.portal_url.is_none()
            && (detected.ac_id.is_some()
                || detected.user_ip.is_some()
                || looks_like_srun_portal(&body))
        {
            detected.portal_url = origin_from_url(&response_url);
        }
        trace.portal_url = detected.portal_url.clone();
        trace.ac_id = detected.ac_id;
        trace.user_ip = detected.user_ip;
        trace.confirms_internet = response_confirms_internet(
            target,
            trace.status,
            trace.location.as_deref(),
            &body,
            &detected,
        );
        (detected, trace)
    }

    async fn probe_srun_target(&self, target: &str) -> (PortalProbe, PortalProbeTrace) {
        let mut trace = PortalProbeTrace {
            target: target.to_string(),
            status: None,
            location: None,
            error: None,
            portal_url: None,
            ac_id: None,
            user_ip: None,
            confirms_internet: false,
        };
        if let Err(err) = validate_request_url(target, UrlPurpose::Portal) {
            trace.error = Some(format!("{err:#}"));
            return (PortalProbe::default(), trace);
        }
        let resp = match self.probe.get(target).send().await {
            Ok(resp) => resp,
            Err(err) => {
                trace.error = Some(format!("{err:#}"));
                return (PortalProbe::default(), trace);
            }
        };

        trace.status = Some(resp.status().as_u16());
        let response_url = resp.url().clone();
        let body = resp.text().await.unwrap_or_default();
        let mut detected = PortalProbe::default();
        merge_probe_text(&mut detected, response_url.as_str());
        merge_probe_text(&mut detected, &body);
        if looks_like_srun_portal(response_url.as_str())
            || looks_like_srun_portal(&body)
            || detected.ac_id.is_some()
            || detected.user_ip.is_some()
            || response_is_jsonp(&body)
        {
            detected.portal_url = origin_from_url(&response_url);
        }
        if detected.user_ip.is_none() {
            detected.user_ip = self.local_ip().ok();
        }
        trace.portal_url = detected.portal_url.clone();
        trace.ac_id = detected.ac_id;
        trace.user_ip = detected.user_ip;
        (detected, trace)
    }

    pub async fn get_login_state(&self) -> Result<LoginState> {
        let probe = self.probe_portal_if_needed().await.unwrap_or_default();
        self.get_login_state_with_probe(&probe).await
    }

    async fn get_login_state_with_probe(&self, probe: &PortalProbe) -> Result<LoginState> {
        let portal_url = self.resolve_portal_url_with_probe(probe).await?;
        let url = format!("{}/cgi-bin/rad_user_info", portal_url.trim_end_matches('/'));
        let ts = now_millis();
        let ts_str = ts.to_string();
        let callback = callback_name(ts);
        let raw = self
            .http
            .get(url)
            .query(&[("callback", callback.as_str()), ("_", ts_str.as_str())])
            .send()
            .await
            .context("failed to send login state request")?
            .text()
            .await
            .context("failed to read login state response")?;

        debug_response("state", &raw);
        parse_login_state(&raw)
    }

    async fn resolve_acid(&self) -> Result<u32> {
        if let Some(id) = self.config.ac_id {
            return Ok(id);
        }
        if self.config.auto_query_acid {
            match self.probe_portal().await {
                Ok(probe) => {
                    if let Some(id) = probe.ac_id {
                        return Ok(id);
                    }
                    bail!("failed to auto detect ac_id; paste the current portal URL or fill ac_id manually");
                }
                Err(err) => bail!("failed to auto detect ac_id: {err:#}"),
            }
        }
        bail!("ac_id is required when auto detection is disabled")
    }

    async fn get_challenge_at(&self, portal_url: &str, ip: &IpAddr, ac_id: u32) -> Result<String> {
        let url = format!("{}/cgi-bin/get_challenge", portal_url.trim_end_matches('/'));
        let ip_str = ip.to_string();
        let ac_id_str = ac_id.to_string();
        let ts = now_millis();
        let ts_str = ts.to_string();
        let callback = callback_name(ts);
        let response = self
            .http
            .get(url)
            .query(&[
                ("callback", callback.as_str()),
                ("username", self.config.username.as_str()),
                ("ip", ip_str.as_str()),
                ("ac_id", ac_id_str.as_str()),
                ("_", ts_str.as_str()),
            ])
            .send()
            .await
            .context("failed to send challenge request")?;
        let status = response.status();
        let raw = response
            .text()
            .await
            .context("failed to read challenge response")?;

        debug_response("challenge", &raw);
        let parsed = parse_challenge_response(&raw).with_context(|| {
            format!(
                "failed to parse challenge response (HTTP {status}); \
                 please check the Portal address and campus network path"
            )
        })?;
        if !parsed.error.is_empty() && parsed.error != "ok" {
            let detail = if parsed.error_msg.is_empty() {
                parsed.error
            } else {
                format!("{}: {}", parsed.error, parsed.error_msg)
            };
            bail!("challenge request rejected: {detail}");
        }
        if parsed.challenge.is_empty() {
            bail!("challenge token missing");
        }
        Ok(parsed.challenge)
    }

    pub fn local_ip(&self) -> Result<IpAddr> {
        if let Some(bind_ip) = self.config.bind_ip {
            return Ok(bind_ip);
        }

        #[cfg(target_os = "windows")]
        if let Some(ip) = windows_private_ipv4() {
            return Ok(IpAddr::V4(ip));
        }

        infer_outbound_ip()
    }

    pub fn effective_user_ip(&self) -> Result<IpAddr> {
        #[cfg(test)]
        if let Some(ip) = self.test_user_ip {
            return Ok(ip);
        }
        if let Some(bind_ip) = self.config.bind_ip {
            return Ok(bind_ip);
        }
        self.local_ip()
            .or_else(|_| self.config.user_ip.context("client ip is required"))
    }

    fn resolve_user_ip(&self) -> Result<IpAddr> {
        self.effective_user_ip()
    }

    async fn resolve_login_context(&self, probe: &PortalProbe) -> Result<(String, u32, IpAddr)> {
        let portal_url = self.resolve_portal_url_with_probe(probe).await?;

        let ac_id = self.config.ac_id.or(probe.ac_id).context(
            "failed to auto detect ac_id; paste the current portal URL or fill ac_id manually",
        )?;
        let user_ip = self
            .effective_user_ip()
            .or_else(|_| probe.user_ip.context("probe missing client ip"))
            .or_else(|_| self.config.user_ip.context("client ip is required"))?;

        Ok((portal_url, ac_id, user_ip))
    }

    async fn resolve_portal_url(&self) -> Result<String> {
        let probe = self.probe_portal_if_needed().await.unwrap_or_default();
        self.resolve_portal_url_with_probe(&probe).await
    }

    async fn resolve_portal_url_with_probe(&self, probe: &PortalProbe) -> Result<String> {
        let configured = self.config.portal_url.trim();
        if !configured.is_empty() {
            validate_request_url(configured, UrlPurpose::Portal)?;
            return Ok(configured.to_string());
        }

        if let Some(portal_url) = probe.portal_url.clone() {
            let parsed = reqwest::Url::parse(&portal_url).context("invalid detected portal url")?;
            let host = parsed
                .host_str()
                .context("detected portal url missing host")?;
            let mut base = format!("{}://{}", parsed.scheme(), host);
            if let Some(port) = parsed.port() {
                base.push(':');
                base.push_str(&port.to_string());
            }
            validate_request_url(&base, UrlPurpose::Portal)?;
            return Ok(base);
        }

        bail!(
            "failed to auto detect portal url; paste the current portal URL in advanced settings"
        );
    }

    pub async fn probe_portal_if_needed(&self) -> Result<PortalProbe> {
        if self.has_login_context() {
            return Ok(PortalProbe::default());
        }
        self.probe_portal_fast().await
    }

    fn has_login_context(&self) -> bool {
        !self.config.portal_url.trim().is_empty()
            && self.config.ac_id.is_some()
            && (self.config.user_ip.is_some() || self.config.bind_ip.is_some())
    }

    fn portal_host(&self) -> Option<String> {
        configured_origin(&self.config.portal_url).and_then(|origin| {
            Url::parse(&origin)
                .ok()
                .and_then(|url| url.host_str().map(ToString::to_string))
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub enum UrlPurpose {
    Portal,
    Probe,
}

pub fn validate_request_url(input: &str, purpose: UrlPurpose) -> Result<()> {
    let parsed = Url::parse(input.trim()).context("invalid url")?;
    match parsed.scheme() {
        "http" | "https" => {}
        _ => bail!("only http and https urls are allowed"),
    }

    let host = parsed.host_str().context("url missing host")?;
    if is_blocked_host(host, purpose) {
        bail!("unsafe local or link-local address is not allowed");
    }
    Ok(())
}

fn deserialize_lossy_string<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(value_to_string(value).unwrap_or_default())
}

fn deserialize_lossy_string_default<'de, D>(
    deserializer: D,
) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_lossy_string(deserializer)
}

fn deserialize_optional_lossy_string<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value.and_then(value_to_string).filter(|s| !s.is_empty()))
}

fn deserialize_optional_ip<'de, D>(deserializer: D) -> std::result::Result<Option<IpAddr>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value
        .and_then(value_to_string)
        .and_then(|text| text.parse::<IpAddr>().ok()))
}

fn value_to_string(value: Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(value) => Some(value.to_string()),
        Value::Null => None,
        other => Some(other.to_string()),
    }
}

fn parse_challenge_response(text: &str) -> Result<ChallengeResponse> {
    let body = strip_jsonp(text);
    if body.is_empty() {
        bail!("server returned an empty challenge response");
    }

    serde_json::from_str(body).with_context(|| {
        let response_kind = match body.chars().find(|ch| !ch.is_whitespace()) {
            Some('<') => "HTML",
            Some('{') | Some('[') => "JSON",
            Some(_) => "plain text",
            None => "empty text",
        };
        format!("server returned {response_kind} instead of SRUN JSON")
    })
}

fn parse_portal_response(text: &str) -> Result<PortalResponse> {
    let body = strip_jsonp(text);
    let parsed =
        serde_json::from_str::<PortalResponse>(body).context("failed to parse portal response")?;
    Ok(parsed)
}

fn parse_login_state(text: &str) -> Result<LoginState> {
    let body = strip_jsonp(text);
    let parsed = serde_json::from_str::<LoginState>(body).context("failed to parse login state")?;
    Ok(parsed)
}

fn format_portal_error(parsed: &PortalResponse) -> String {
    let mut parts = vec![format!("login failed: {}", parsed.error)];
    if let Some(ecode) = &parsed.ecode {
        if !ecode.is_empty() && ecode != &parsed.error {
            parts.push(format!("ecode={ecode}"));
        }
    }
    if !parsed.error_msg.is_empty() {
        parts.push(parsed.error_msg.clone());
    }
    if !parsed.res.is_empty() && parsed.res != parsed.error_msg {
        parts.push(parsed.res.clone());
    }
    parts.join("; ")
}

fn strip_jsonp(text: &str) -> &str {
    let trimmed = text.trim().trim_start_matches('\u{feff}').trim();
    if let Some(open) = trimmed.find('(') {
        if let Some(close) = trimmed.rfind(')') {
            if close > open {
                return &trimmed[open + 1..close];
            }
        }
    }
    trimmed
}

fn parse_acid_from_text(text: &str) -> Option<u32> {
    let re = Regex::new(r"(?:ac_id=|/index_)(\d+)").ok()?;
    let caps = re.captures(text)?;
    caps.get(1)?.as_str().parse().ok()
}

fn parse_user_ip_from_text(text: &str) -> Option<IpAddr> {
    let re = Regex::new(r"(?:wlanuserip=|user_ip=|userip=)([0-9a-fA-F:\.]+)").ok()?;
    let caps = re.captures(text)?;
    caps.get(1)?.as_str().parse().ok()
}

fn parse_portal_url_from_text(text: &str) -> Option<String> {
    let endpoint_re =
        Regex::new(r#"https?://[^\s'"<>]+(?:srun_portal_success|srun_portal|cgi-bin|get_challenge|rad_user_info|index_\d+)[^\s'"<>]*"#)
            .ok()?;
    if let Some(matched) = endpoint_re.find(text) {
        return Some(matched.as_str().replace("&amp;", "&"));
    }

    let query_re =
        Regex::new(r#"https?://[^\s'"<>]+(?:[?&](?:ac_id|wlanuserip)=)[^\s'"<>]*"#).ok()?;
    query_re
        .find(text)
        .map(|m| m.as_str().replace("&amp;", "&"))
}

fn merge_probe_text(probe: &mut PortalProbe, text: &str) {
    if probe.ac_id.is_none() {
        probe.ac_id = parse_acid_from_text(text);
    }
    if probe.user_ip.is_none() {
        probe.user_ip = parse_user_ip_from_text(text);
    }
    if probe.portal_url.is_none() {
        probe.portal_url = parse_portal_url_from_text(text);
    }
}

fn merge_probe(target: &mut PortalProbe, source: PortalProbe) {
    if target.ac_id.is_none() {
        target.ac_id = source.ac_id;
    }
    if target.user_ip.is_none() {
        target.user_ip = source.user_ip;
    }
    if target.portal_url.is_none() {
        target.portal_url = source.portal_url;
    }
}

fn probe_has_identity(probe: &PortalProbe) -> bool {
    probe.portal_url.is_some() && probe.ac_id.is_some() && probe.user_ip.is_some()
}

fn response_confirms_internet(
    target: &str,
    status: Option<u16>,
    location: Option<&str>,
    body: &str,
    detected: &PortalProbe,
) -> bool {
    if location.is_some()
        || detected.portal_url.is_some()
        || !status
            .map(|status| (200..300).contains(&status))
            .unwrap_or(false)
        || looks_like_srun_portal(body)
    {
        return false;
    }

    let normalized_target = target.trim().to_ascii_lowercase();
    if normalized_target.contains("msftconnecttest.com/connecttest.txt") {
        return body.trim() == "Microsoft Connect Test";
    }
    if normalized_target.contains("neverssl.com") {
        return body.to_ascii_lowercase().contains("neverssl");
    }

    true
}

fn looks_like_srun_portal(text: &str) -> bool {
    text.contains("srun_portal")
        || text.contains("get_challenge")
        || text.contains("rad_user_info")
        || text.contains("srun_bx1")
        || text.contains("ac_id")
}

fn response_is_jsonp(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.starts_with("jQuery") && trimmed.contains('(') && trimmed.ends_with(')')
}

fn configured_origin(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    Url::parse(trimmed)
        .ok()
        .and_then(|url| origin_from_url(&url))
}

fn is_blocked_host(host: &str, purpose: UrlPurpose) -> bool {
    let host = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if matches!(host.as_str(), "localhost" | "0.0.0.0" | "::" | "::1") {
        return true;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(ip) => is_blocked_ipv4(ip, purpose),
            IpAddr::V6(ip) => ip.is_loopback() || ip.is_unspecified(),
        };
    }
    false
}

fn is_blocked_ipv4(ip: Ipv4Addr, purpose: UrlPurpose) -> bool {
    let [a, b, _, _] = ip.octets();
    if a == 127 || a == 0 || a == 169 && b == 254 {
        return true;
    }
    matches!(purpose, UrlPurpose::Portal) && a == 198 && (b == 18 || b == 19)
}

fn candidate_origins_from_ip(ip: Ipv4Addr) -> Vec<String> {
    let [a, b, c, _] = ip.octets();
    let mut origins = Vec::new();
    for candidate in [
        Ipv4Addr::new(a, b, c, 1),
        Ipv4Addr::new(a, b, 0, 1),
        Ipv4Addr::new(a, 129, 1, 1),
        Ipv4Addr::new(a, 129, 0, 1),
        Ipv4Addr::new(a, 0, 0, 1),
    ] {
        push_unique_target(&mut origins, &format!("http://{candidate}"));
    }
    origins
}

fn origin_from_url(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    let mut origin = format!("{}://{}", url.scheme(), host);
    if let Some(port) = url.port() {
        origin.push(':');
        origin.push_str(&port.to_string());
    }
    Some(origin)
}

fn infer_outbound_ip() -> Result<IpAddr> {
    let sock = UdpSocket::bind("0.0.0.0:0").context("failed to bind udp socket")?;
    sock.connect("8.8.8.8:80")
        .context("failed to infer outbound ip")?;
    let addr = sock.local_addr().context("failed to read local addr")?;
    match addr {
        SocketAddr::V4(v4) => Ok(IpAddr::V4(*v4.ip())),
        SocketAddr::V6(_) => Err(anyhow!("ipv6 is not supported for this portal")),
    }
}

fn fallback_bind_ip(excluded: IpAddr) -> Option<IpAddr> {
    #[cfg(target_os = "windows")]
    let candidates = windows_private_ipv4()
        .map(IpAddr::V4)
        .into_iter()
        .chain(infer_outbound_ip().ok());

    #[cfg(not(target_os = "windows"))]
    let candidates = infer_outbound_ip().ok().into_iter();

    candidates
        .filter(|candidate| *candidate != excluded)
        .find(|candidate| ensure_bind_ip_available(*candidate).is_ok())
}

#[cfg(target_os = "windows")]
fn windows_private_ipv4() -> Option<Ipv4Addr> {
    let mut command = Command::new("ipconfig");
    command.creation_flags(CREATE_NO_WINDOW);
    let output = crate::command_output_with_timeout(command, DIAGNOSTIC_COMMAND_TIMEOUT).ok()?;
    let text = crate::decode_windows_command_output(&output.stdout);
    choose_windows_private_ipv4(&text)
}

#[cfg(target_os = "windows")]
#[derive(Debug, Clone, Default)]
struct WindowsIpCandidate {
    alias: String,
    description: String,
    ip: Option<Ipv4Addr>,
    has_gateway: bool,
}

#[cfg(target_os = "windows")]
fn choose_windows_private_ipv4(text: &str) -> Option<Ipv4Addr> {
    let mut candidates = parse_windows_ip_candidates(text);
    candidates.retain(|item| item.ip.is_some_and(is_usable_private_ipv4));

    candidates
        .iter()
        .find(|item| {
            item.ip.is_some_and(|ip| ip.octets()[0] == 10)
                && item.has_gateway
                && !is_virtual_interface_name(&item.alias, &item.description)
        })
        .and_then(|item| item.ip)
        .or_else(|| {
            candidates
                .iter()
                .find(|item| {
                    item.has_gateway && !is_virtual_interface_name(&item.alias, &item.description)
                })
                .and_then(|item| item.ip)
        })
        .or_else(|| {
            candidates
                .iter()
                .find(|item| item.ip.is_some_and(|ip| ip.octets()[0] == 10))
                .and_then(|item| item.ip)
        })
        .or_else(|| candidates.first().and_then(|item| item.ip))
}

#[cfg(target_os = "windows")]
fn parse_windows_ip_candidates(text: &str) -> Vec<WindowsIpCandidate> {
    let ipv4_re = Regex::new(r"(?i)(?:IPv4[^:\r\n]*:\s*)(\d+\.\d+\.\d+\.\d+)").ok();
    let mut items = Vec::new();
    let mut current: Option<WindowsIpCandidate> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim_end();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if trimmed.ends_with(':') && !trimmed.contains(" . ") {
            if let Some(item) = current.take() {
                if item.ip.is_some() {
                    items.push(item);
                }
            }
            current = Some(WindowsIpCandidate {
                alias: trimmed.trim_end_matches(':').to_string(),
                ..WindowsIpCandidate::default()
            });
            continue;
        }

        let Some(item) = current.as_mut() else {
            continue;
        };

        if let Some((key, value)) = trimmed.split_once(':') {
            let key = key.trim();
            let key_lower = key.to_ascii_lowercase();
            let value = value.trim();
            if key_lower.contains("description") || key.contains("描述") {
                item.description = value.to_string();
            } else if key_lower.contains("ipv4") || key.contains("IPv4") {
                item.ip = ipv4_re
                    .as_ref()
                    .and_then(|re| re.captures(trimmed))
                    .and_then(|caps| caps.get(1))
                    .and_then(|m| m.as_str().parse::<Ipv4Addr>().ok());
            } else if key_lower.contains("default gateway") || key.contains("默认网关") {
                item.has_gateway |= value.parse::<Ipv4Addr>().is_ok() && value != "0.0.0.0";
            }
        } else if item.has_gateway {
            continue;
        } else if trimmed.parse::<Ipv4Addr>().is_ok() && trimmed != "0.0.0.0" {
            item.has_gateway = true;
        }
    }

    if let Some(item) = current {
        if item.ip.is_some() {
            items.push(item);
        }
    }
    items
}

#[cfg(target_os = "windows")]
fn is_virtual_interface_name(alias: &str, description: &str) -> bool {
    let text = format!("{alias} {description}").to_ascii_lowercase();
    [
        "easyconnect",
        "sangfor",
        "tun",
        "tap",
        "wintun",
        "meta",
        "mihomo",
        "clash",
        "sing-box",
        "singbox",
        "v2ray",
        "nekoray",
        "openvpn",
        "wireguard",
        "hypomux",
        "dispatch",
        "teaming",
        "virtual",
        "vmware",
        "hyper-v",
        "wsl",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

#[cfg(target_os = "windows")]
fn is_usable_private_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    if a == 127 || a == 169 && b == 254 || a == 198 && (b == 18 || b == 19) {
        return false;
    }
    a == 10 || a == 172 && (16..=31).contains(&b) || a == 192 && b == 168
}

fn ensure_bind_ip_available(ip: IpAddr) -> Result<()> {
    match ip {
        IpAddr::V4(ip) => {
            if ip.is_unspecified() || ip.is_loopback() || ip.is_link_local() {
                bail!("selected network outlet IP must be a normal local IPv4 address");
            }
            UdpSocket::bind(SocketAddr::new(IpAddr::V4(ip), 0)).with_context(|| {
                format!("selected network outlet IP {ip} is not available on this computer")
            })?;
            Ok(())
        }
        IpAddr::V6(_) => bail!("ipv6 is not supported for SRUN login outlet"),
    }
}

fn push_unique_target(targets: &mut Vec<String>, target: &str) {
    let target = target.trim();
    if target.is_empty() {
        return;
    }
    if !targets.iter().any(|existing| existing == target) {
        targets.push(target.to_string());
    }
}

fn debug_response(kind: &str, raw: &str) {
    tracing::debug!(
        target: "gdou-net-login",
        "{} response: {}",
        kind,
        summarize_response(raw)
    );
}

fn summarize_response(raw: &str) -> String {
    let body = strip_jsonp(raw);
    match serde_json::from_str::<Value>(body) {
        Ok(Value::Object(map)) => {
            let mut parts = Vec::new();
            for key in ["error", "ecode", "res", "error_msg", "suc_msg"] {
                if let Some(value) = map
                    .get(key)
                    .and_then(|value| value_to_string(value.clone()))
                {
                    parts.push(format!("{key}={}", shorten_text(&value, 48)));
                }
            }
            if parts.is_empty() {
                format!("json object keys={}", map.len())
            } else {
                parts.join("; ")
            }
        }
        _ => format!("{} bytes", raw.len()),
    }
}

fn shorten_text(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let shortened: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{shortened}...")
    } else {
        shortened
    }
}

#[cfg(target_os = "windows")]
fn system_proxy_status() -> Option<String> {
    let mut query_server = Command::new("reg");
    query_server
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
            "/v",
            "ProxyServer",
        ])
        .creation_flags(CREATE_NO_WINDOW);
    let output =
        crate::command_output_with_timeout(query_server, DIAGNOSTIC_COMMAND_TIMEOUT).ok()?;
    if !output.status.success() {
        return None;
    }
    let text = crate::decode_windows_command_output(&output.stdout);
    let server = text
        .lines()
        .find(|line| line.contains("ProxyServer"))?
        .split_whitespace()
        .last()?
        .to_string();

    let mut query_enabled = Command::new("reg");
    query_enabled
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
            "/v",
            "ProxyEnable",
        ])
        .creation_flags(CREATE_NO_WINDOW);
    let enabled = crate::command_output_with_timeout(query_enabled, DIAGNOSTIC_COMMAND_TIMEOUT)
        .ok()
        .map(|output| {
            let text = crate::decode_windows_command_output(&output.stdout);
            text.contains("0x1")
        })
        .unwrap_or(false);

    enabled.then_some(server)
}

#[cfg(not(target_os = "windows"))]
fn system_proxy_status() -> Option<String> {
    None
}

#[cfg(target_os = "windows")]
fn route_to(target: &str) -> Option<RouteInfo> {
    let mut command = Command::new("powershell");
    command
        .args([
            "-NoProfile",
            "-Command",
            &format!(
                "Find-NetRoute -RemoteIPAddress '{}' | Select-Object -First 1 IPAddress,InterfaceAlias,NextHop | ConvertTo-Json -Compress",
                target.replace('\'', "''")
            ),
        ])
        .creation_flags(CREATE_NO_WINDOW);
    let output = crate::command_output_with_timeout(command, DIAGNOSTIC_COMMAND_TIMEOUT).ok()?;
    if !output.status.success() {
        return None;
    }
    let text = crate::decode_windows_command_output(&output.stdout);
    let value: Value = serde_json::from_str(text.trim()).ok()?;
    let interface = value.get("InterfaceAlias")?.as_str()?.to_string();
    let source = value
        .get("IPAddress")
        .and_then(|value| value.as_str())
        .and_then(|value| value.parse::<IpAddr>().ok());
    let next_hop = value
        .get("NextHop")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
        .map(ToString::to_string);
    let virtual_route = is_virtual_route(&interface, source.as_ref(), next_hop.as_deref());
    Some(RouteInfo {
        interface,
        source,
        next_hop,
        virtual_route,
    })
}

#[cfg(not(target_os = "windows"))]
fn route_to(_target: &str) -> Option<RouteInfo> {
    None
}

#[cfg(target_os = "windows")]
fn tun_detected() -> bool {
    let mut command = Command::new("powershell");
    command
        .args([
            "-NoProfile",
            "-Command",
            "Get-NetAdapter | Where-Object { $_.Status -eq 'Up' } | Select-Object -ExpandProperty Name",
        ])
        .creation_flags(CREATE_NO_WINDOW);
    let Ok(output) = crate::command_output_with_timeout(command, DIAGNOSTIC_COMMAND_TIMEOUT) else {
        return false;
    };
    let text = crate::decode_windows_command_output(&output.stdout).to_ascii_lowercase();
    [
        "tun", "tap", "wintun", "meta", "mihomo", "clash", "sing", "v2ray", "nekoray",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

#[cfg(not(target_os = "windows"))]
fn tun_detected() -> bool {
    false
}

#[cfg(target_os = "windows")]
fn is_virtual_route(interface: &str, source: Option<&IpAddr>, next_hop: Option<&str>) -> bool {
    let interface = interface.to_ascii_lowercase();
    let name_matches = [
        "tun", "tap", "wintun", "meta", "mihomo", "clash", "sing", "v2ray", "nekoray",
    ]
    .iter()
    .any(|needle| interface.contains(needle));
    let source_matches = source.is_some_and(is_proxy_reserved_ip);
    let next_hop_matches = next_hop
        .and_then(|value| value.parse::<IpAddr>().ok())
        .as_ref()
        .is_some_and(is_proxy_reserved_ip);
    name_matches || source_matches || next_hop_matches
}

#[cfg(target_os = "windows")]
fn is_proxy_reserved_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, _, _] = ip.octets();
            a == 198 && (b == 18 || b == 19)
        }
        IpAddr::V6(_) => false,
    }
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn callback_name(timestamp: u128) -> String {
    format!("jQuery1124_{timestamp}")
}

fn hmac_md5_hex(password: &str, token: &str) -> Result<String> {
    let mut mac = HmacMd5::new_from_slice(token.as_bytes()).context("failed to initialize hmac")?;
    mac.update(password.as_bytes());
    Ok(format!("{:x}", mac.finalize().into_bytes()))
}

fn sha1_hex(input: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(input.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn xencode(msg: &str, key: &str) -> Vec<u8> {
    if msg.is_empty() {
        return vec![];
    }
    let mut msg = mix(msg.as_bytes(), true);
    let key = mix(key.as_bytes(), false);
    let len = msg.len();
    let last = len - 1;
    let mut right = msg[last];
    let c: u32 = 0x9e37_79b9;
    let mut d: u32 = 0;
    let count = 6 + 52 / len;
    for _ in 0..count {
        d = d.wrapping_add(c);
        let e = d >> 2 & 3;
        for p in 0..=last {
            let left = msg[(p + 1) % len];
            right = ((right >> 5) ^ (left << 2))
                .wrapping_add((left >> 3 ^ right << 4) ^ (d ^ left))
                .wrapping_add(key[(p & 3) ^ e as usize] ^ right)
                .wrapping_add(msg[p]);
            msg[p] = right;
        }
    }
    split(msg, false)
}

fn mix(buffer: &[u8], append_size: bool) -> Vec<u32> {
    let mut res: Vec<u32> = buffer
        .chunks(4)
        .map(|chunk| {
            u32::from_le_bytes(chunk.try_into().unwrap_or_else(|_| {
                let mut last_chunk = [0u8, 0, 0, 0];
                last_chunk[..chunk.len()].copy_from_slice(chunk);
                last_chunk
            }))
        })
        .collect();
    if append_size {
        res.push(buffer.len() as u32);
    }
    res
}

fn split(buffer: Vec<u32>, include_size: bool) -> Vec<u8> {
    let len = buffer.len();
    let size_record = buffer[len - 1];
    if include_size {
        let size = ((len - 1) * 4) as u32;
        if size_record < size.saturating_sub(3) || size_record > size {
            return vec![];
        }
    }

    let mut bytes: Vec<u8> = buffer.iter().flat_map(|i| i.to_le_bytes()).collect();
    if include_size {
        bytes.truncate(size_record as usize);
    }
    bytes
}

fn fkbase64(payload: Vec<u8>) -> Result<String> {
    let alphabet =
        Alphabet::new(BASE64_ALPHABET).map_err(|err| anyhow!("invalid base64 alphabet: {err}"))?;
    let engine = GeneralPurpose::new(&alphabet, GeneralPurposeConfig::new());
    Ok(engine.encode(payload))
}

#[cfg(test)]
mod tests {
    use super::{
        ensure_bind_ip_available, parse_login_state, parse_portal_response, validate_request_url,
        PortalOnlineStatus, SrunClient, UrlPurpose,
    };
    use crate::config::AppConfig;

    #[cfg(target_os = "windows")]
    use super::choose_windows_private_ipv4;
    use std::collections::VecDeque;
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    enum MockReply {
        Body(u16, &'static str),
        Close,
    }

    struct MockPortal {
        addr: std::net::SocketAddr,
        requests: Arc<Mutex<Vec<String>>>,
        task: JoinHandle<()>,
    }

    impl MockPortal {
        async fn start(replies: Vec<MockReply>) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
            let requests = Arc::new(Mutex::new(Vec::new()));
            let task_requests = requests.clone();
            let task_replies = replies.clone();
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let task_requests = task_requests.clone();
                    let task_replies = task_replies.clone();
                    tokio::spawn(async move {
                        let mut buffer = vec![0u8; 8192];
                        let Ok(size) = stream.read(&mut buffer).await else {
                            return;
                        };
                        let request = String::from_utf8_lossy(&buffer[..size]);
                        let path = request
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or_default()
                            .to_string();
                        task_requests.lock().unwrap().push(path);

                        let reply = task_replies
                            .lock()
                            .unwrap()
                            .pop_front()
                            .unwrap_or(MockReply::Close);
                        let MockReply::Body(status, body) = reply else {
                            return;
                        };
                        let reason = if status == 200 { "OK" } else { "Error" };
                        let response = format!(
                            "HTTP/1.1 {status} {reason}\r\n\
                             Content-Type: application/javascript\r\n\
                             Content-Length: {}\r\n\
                             Connection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                    });
                }
            });
            Self {
                addr,
                requests,
                task,
            }
        }

        fn paths(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for MockPortal {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn test_config(port: u16) -> AppConfig {
        AppConfig {
            portal_url: format!("http://portal.test:{port}"),
            username: "student".to_string(),
            ac_id: Some(1),
            user_ip: Some("10.0.0.8".parse().unwrap()),
            ..AppConfig::default()
        }
    }

    async fn test_client(portal: &MockPortal) -> SrunClient {
        let mut config = test_config(portal.addr.port());
        config.probe_url = format!("http://portal.test:{}/connecttest.txt", portal.addr.port());
        SrunClient::new_for_test(config, portal.addr, "10.0.0.8".parse().unwrap()).unwrap()
    }

    #[test]
    fn parses_numeric_portal_response_fields() {
        let parsed =
            parse_portal_response(r#"callback({"error":"ok","res":0,"error_msg":0})"#).unwrap();

        assert_eq!(parsed.error, "ok");
        assert_eq!(parsed.res, "0");
        assert_eq!(parsed.error_msg, "0");
    }

    #[test]
    fn parses_numeric_login_state_fields() {
        let parsed =
            parse_login_state(r#"callback({"error":"ok","online_ip":"10.0.0.8","res":0})"#)
                .unwrap();

        assert_eq!(parsed.error, "ok");
        assert_eq!(parsed.online_ip.unwrap().to_string(), "10.0.0.8");
        assert_eq!(parsed.res.as_deref(), Some("0"));
    }

    #[test]
    fn rejects_invalid_bind_ip() {
        let err = ensure_bind_ip_available(IpAddr::V4(Ipv4Addr::LOCALHOST)).unwrap_err();
        assert!(err.to_string().contains("normal local IPv4"));
    }

    #[test]
    fn rejects_local_and_proxy_reserved_request_urls() {
        for target in [
            "http://localhost/",
            "http://127.0.0.1/",
            "http://0.0.0.0/",
            "http://169.254.1.1/",
            "file:///C:/Windows/win.ini",
        ] {
            assert!(
                validate_request_url(target, UrlPurpose::Probe).is_err(),
                "{target} should be rejected"
            );
        }

        assert!(validate_request_url("http://198.18.0.1/", UrlPurpose::Portal).is_err());
        assert!(validate_request_url("http://198.18.0.1/", UrlPurpose::Probe).is_ok());
        assert!(validate_request_url("http://10.129.1.1/", UrlPurpose::Portal).is_ok());
    }

    #[test]
    fn login_state_not_online_is_not_treated_as_online() {
        let parsed = parse_login_state(
            r#"callback({"error":"not_online","online_ip":"","res":"not_online"})"#,
        )
        .unwrap();

        assert_ne!(parsed.error, "ok");
        assert!(parsed.online_ip.is_none());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_ip_selection_skips_virtual_ten_dot_adapter() {
        let ipconfig = r#"
Windows IP Configuration

Ethernet adapter HypoMuxPlus:

   Description . . . . . . . . . . . : Network Dispatch Adapter
   IPv4 Address. . . . . . . . . . . : 10.20.30.40(Preferred)
   Default Gateway . . . . . . . . . : 10.20.30.1

Wireless LAN adapter WLAN:

   Description . . . . . . . . . . . : Intel(R) Wi-Fi
   IPv4 Address. . . . . . . . . . . : 10.0.2.20(Preferred)
   Default Gateway . . . . . . . . . : 10.0.2.1
"#;

        assert_eq!(
            choose_windows_private_ipv4(ipconfig).unwrap(),
            Ipv4Addr::new(10, 0, 2, 20)
        );
    }

    #[tokio::test]
    async fn mock_portal_already_online_does_not_login_again() {
        let portal = MockPortal::start(vec![MockReply::Body(
            200,
            r#"callback({"error":"ok","online_ip":"10.0.0.8"})"#,
        )])
        .await;
        let client = test_client(&portal).await;

        assert_eq!(client.login("password").await.unwrap(), "already online");
        let paths = portal.paths();
        assert_eq!(paths.len(), 1);
        assert!(paths[0].starts_with("/cgi-bin/rad_user_info"));
    }

    #[tokio::test]
    async fn mock_portal_login_and_reconnect_recovery_succeed() {
        let portal = MockPortal::start(vec![
            MockReply::Body(
                200,
                r#"callback({"error":"not_online","res":"not_online"})"#,
            ),
            MockReply::Body(
                200,
                r#"callback({"error":"not_online","res":"not_online"})"#,
            ),
            MockReply::Body(
                200,
                r#"callback({"error":"ok","challenge":"challenge-token"})"#,
            ),
            MockReply::Body(200, r#"callback({"error":"ok","res":"login ok"})"#),
            MockReply::Body(200, r#"callback({"error":"ok","online_ip":"10.0.0.8"})"#),
        ])
        .await;
        let client = test_client(&portal).await;

        assert_eq!(
            client.probe_online_status().await.unwrap(),
            PortalOnlineStatus::Offline
        );
        assert_eq!(client.login("password").await.unwrap(), "login ok");
        assert_eq!(
            client.probe_online_status().await.unwrap(),
            PortalOnlineStatus::Online
        );
        let paths = portal.paths();
        assert_eq!(paths.len(), 5);
        assert!(paths[0].starts_with("/cgi-bin/rad_user_info"));
        assert!(paths[1].starts_with("/cgi-bin/rad_user_info"));
        assert!(paths[2].starts_with("/cgi-bin/get_challenge"));
        assert!(paths[3].starts_with("/cgi-bin/srun_portal"));
        assert!(paths[4].starts_with("/cgi-bin/rad_user_info"));
    }

    #[tokio::test]
    async fn mock_portal_status_interface_failure_is_not_offline() {
        let portal = MockPortal::start(vec![MockReply::Close]).await;
        let client = test_client(&portal).await;

        let error = client.probe_online_status().await.unwrap_err();
        assert!(!error.to_string().is_empty());
        assert_eq!(portal.paths().len(), 1);
    }

    #[tokio::test]
    async fn mock_portal_unknown_status_is_not_treated_as_offline() {
        let portal = MockPortal::start(vec![MockReply::Body(
            200,
            r#"callback({"error":"server_busy","error_msg":"try later"})"#,
        )])
        .await;
        let client = test_client(&portal).await;

        assert_eq!(
            client.probe_online_status().await.unwrap(),
            PortalOnlineStatus::Unknown
        );
    }

    #[tokio::test]
    async fn unknown_portal_status_uses_open_internet_fallback() {
        let portal = MockPortal::start(vec![
            MockReply::Body(
                200,
                r#"callback({"error":"server_busy","error_msg":"try later"})"#,
            ),
            MockReply::Body(200, "probe ok"),
        ])
        .await;
        let client = test_client(&portal).await;

        let assessment = client.assess_online_status().await;
        assert_eq!(assessment.status, PortalOnlineStatus::Online);
        assert!(assessment.detail.unwrap().contains("外网探测正常"));
    }

    #[tokio::test]
    async fn unknown_portal_status_with_captive_probe_is_offline() {
        let portal = MockPortal::start(vec![
            MockReply::Body(
                200,
                r#"callback({"error":"server_busy","error_msg":"try later"})"#,
            ),
            MockReply::Body(
                200,
                r#"<html><script src="/srun_portal.js"></script></html>"#,
            ),
            MockReply::Close,
            MockReply::Close,
        ])
        .await;
        let client = test_client(&portal).await;

        let assessment = client.assess_online_status().await;
        assert_eq!(assessment.status, PortalOnlineStatus::Offline);
        assert!(assessment.detail.unwrap().contains("外网探测未通过"));
    }

    #[tokio::test]
    async fn mock_portal_challenge_error_is_reported() {
        let portal = MockPortal::start(vec![
            MockReply::Body(
                200,
                r#"callback({"error":"not_online","res":"not_online"})"#,
            ),
            MockReply::Body(
                200,
                r#"callback({"error":"challenge_error","error_msg":"bad ip"})"#,
            ),
        ])
        .await;
        let client = test_client(&portal).await;

        let error = client.login("password").await.unwrap_err().to_string();
        assert!(error.contains("challenge request rejected"));
        assert!(error.contains("bad ip"));
    }
}
