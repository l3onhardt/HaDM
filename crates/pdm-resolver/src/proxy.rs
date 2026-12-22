use pdm_ipc::{ProxyConfig, ProxyScheme};
use url::Url;

fn bypass(host: &str, list: &str) -> bool {
    list.split([';', ','])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .any(|s| {
            let pattern = s.to_ascii_lowercase();
            if pattern == "<local>" {
                return !host.contains('.');
            }
            if let Some((prefix, suffix)) = pattern.split_once('*') {
                return host.starts_with(prefix) && host.ends_with(suffix);
            }
            let domain = pattern.trim_start_matches('.');
            host == domain || host.ends_with(&format!(".{domain}"))
        })
}
fn parse(server: &str, scheme: &str) -> Option<String> {
    let mut selected = server.trim();
    let mut socks = false;
    if selected.contains('=') && !selected.contains("://")
        || selected.starts_with("http=")
        || selected.starts_with("https=")
        || selected.starts_with("socks=")
    {
        let map: std::collections::HashMap<_, _> = selected
            .split(';')
            .filter_map(|s| s.trim().split_once('='))
            .collect();
        selected = if let Some(v) = map.get(scheme).or_else(|| map.get("http")) {
            v
        } else {
            socks = true;
            map.get("socks")?
        };
    }
    let raw = if selected.contains("://") {
        selected.to_owned()
    } else {
        format!("{}://{selected}", if socks { "socks5h" } else { "http" })
    };
    let url = Url::parse(&raw).ok()?;
    (matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h")
        && url.host_str().is_some()
        && url.port_or_known_default().is_some())
    .then_some(raw)
}
#[cfg(windows)]
fn system(host: &str, scheme: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::*;
    let read = |name: &str, kind: u32| {
        let mut buf = vec![0u16; 16384];
        let mut len = (buf.len() * 2) as u32;
        let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let rc = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                windows_sys::core::w!(
                    r"Software\Microsoft\Windows\CurrentVersion\Internet Settings"
                ),
                name.as_ptr(),
                kind,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if rc != 0 {
            return None;
        }
        buf.truncate(len as usize / 2);
        Some(buf)
    };
    if read("ProxyEnable", RRF_RT_REG_DWORD)? != [1, 0] {
        return None;
    }
    let string = |name| {
        read(name, RRF_RT_REG_SZ).map(|v| {
            String::from_utf16_lossy(&v)
                .trim_end_matches('\0')
                .to_owned()
        })
    };
    if bypass(host, &string("ProxyOverride").unwrap_or_default()) {
        return None;
    }
    parse(&string("ProxyServer")?, scheme)
}
pub fn effective(config: Option<&ProxyConfig>, raw: &str) -> Option<String> {
    if let Some(c) = config {
        return Some(
            pdm_net::ProxyConfig {
                scheme: match c.scheme {
                    ProxyScheme::Http => "http",
                    ProxyScheme::Socks5 => "socks5",
                }
                .into(),
                host: c.host.clone(),
                port: c.port,
            }
            .to_proxy_url(),
        );
    }
    let url = Url::parse(raw).ok()?;
    let host = url.host_str()?;
    if bypass(host, &std::env::var("NO_PROXY").unwrap_or_default())
        || host == "localhost"
        || url.host().is_some_and(|h| match h {
            url::Host::Ipv4(ip) => ip.is_loopback(),
            url::Host::Ipv6(ip) => ip.is_loopback(),
            _ => false,
        })
    {
        return None;
    }
    for key in ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"] {
        if let Ok(s) = std::env::var(key)
            && let Some(proxy) = parse(&s, url.scheme())
        {
            return Some(proxy);
        }
    }
    #[cfg(windows)]
    {
        system(host, url.scheme())
    }
    #[cfg(not(windows))]
    {
        None
    }
}
pub fn client(config: Option<&ProxyConfig>) -> reqwest::ClientBuilder {
    let config = config.cloned();
    reqwest::Client::builder()
        .no_proxy()
        .proxy(reqwest::Proxy::custom(move |url| {
            effective(config.as_ref(), url.as_str())
        }))
}
pub fn transport(proxy: Option<&str>) -> crate::Result<pdm_net::ReqwestTransport> {
    let proxy = proxy.and_then(|s| Url::parse(s).ok()).and_then(|u| {
        Some(pdm_net::ProxyConfig {
            scheme: u.scheme().into(),
            host: u.host_str()?.into(),
            port: u.port_or_known_default()?,
        })
    });
    pdm_net::ReqwestTransport::new(pdm_net::ReqwestTransportConfig {
        proxy,
        ..Default::default()
    })
    .map_err(crate::failed)
}
#[test]
fn windows_rules() {
    assert_eq!(
        parse("http=h:88;https=b:99", "https").unwrap(),
        "http://b:99"
    );
    assert_eq!(parse("socks=s:1080", "https").unwrap(), "socks5h://s:1080");
    assert!(bypass("a.example.org", "<local>;*.example.org"));
    assert!(!bypass("badexample.org", "*.example.org"));
}
