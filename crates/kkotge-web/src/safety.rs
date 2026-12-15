//! 주소 검사 (SSRF 방지).
//!
//! 모델이 고른 URL 로 요청을 보내므로 두 단계로 주소를 막는다.
//!
//! | 대상 | `allow_private_hosts = false` (기본) | `true` |
//! |---|---|---|
//! | 클라우드 메타데이터 (169.254.0.0/16, 100.100.100.200, 168.63.129.16, fd00:ec2::254, `metadata.google.internal` 등) | 차단 | **차단** |
//! | localhost·사설망·CGNAT·고유 로컬 등 | 차단 | 허용 |
//!
//! 메타데이터 엔드포인트는 클라우드 자격 증명을 돌려주므로 어떤 설정으로도 열 수 없다.
//! - URL 의 호스트가 IP 리터럴이거나 알려진 이름이면 요청 전에 거부한다.
//!   `0xA9FEA9FE`, `2852039166` 같은 변형 표기는 URL 파서가 IPv4 로 정규화하므로 같이 걸린다.
//! - 도메인은 DNS 해석 결과를 검사하는 리졸버를 거친다 (리다이렉트와 DNS 리바인딩도 같은 리졸버를 탄다).
//! - IPv6 안에 IPv4 를 담는 표기(IPv4-mapped, IPv4-compatible, NAT64, 6to4, Teredo)는 풀어서 IPv4 기준으로 판단한다.
//! - 리다이렉트는 최대 5번, 각 단계 URL 도 같은 검사를 한다.
//!
//! HTTP(S) 프록시를 거치면 이름 해석은 프록시가 하므로 DNS 검사는 적용되지 않는다 (리터럴·이름 검사는 적용).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use url::Url;

/// 클라우드 메타데이터 서비스 호스트 이름. 설정과 무관하게 항상 차단한다.
const METADATA_HOSTS: &[&str] =
    &["metadata.google.internal", "metadata.goog", "instance-data", "instance-data.ec2.internal"];

/// IPv6 안에 담긴 IPv4 주소를 꺼낸다.
fn embedded_ipv4(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    let seg = v6.segments();
    let tail = Ipv4Addr::new((seg[6] >> 8) as u8, seg[6] as u8, (seg[7] >> 8) as u8, seg[7] as u8);
    if let Some(v4) = v6.to_ipv4_mapped() {
        return Some(v4); // ::ffff:a.b.c.d
    }
    if seg[..6] == [0; 6] && !v6.is_loopback() && !v6.is_unspecified() {
        return Some(tail); // ::a.b.c.d (IPv4-compatible, 폐기됐지만 일부 스택이 처리)
    }
    if seg[0] == 0x64 && seg[1] == 0xff9b && seg[2..6] == [0; 4] {
        return Some(tail); // 64:ff9b::/96 NAT64
    }
    if seg[0] == 0x2002 {
        return Some(Ipv4Addr::new((seg[1] >> 8) as u8, seg[1] as u8, (seg[2] >> 8) as u8, seg[2] as u8)); // 6to4
    }
    if seg[0] == 0x2001 && seg[1] == 0 {
        let (a, b) = (!seg[6], !seg[7]); // Teredo: 클라이언트 주소는 비트 반전
        return Some(Ipv4Addr::new((a >> 8) as u8, a as u8, (b >> 8) as u8, b as u8));
    }
    None
}

/// 클라우드 메타데이터 엔드포인트면 true. `allow_private_hosts` 와 무관하게 막는다.
pub fn is_metadata_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            (o[0] == 169 && o[1] == 254) // 링크 로컬 전체: AWS·GCP·Azure·OCI·DO (169.254.169.254), ECS (169.254.170.2)
                || o == [100, 100, 100, 200] // Alibaba Cloud
                || o == [168, 63, 129, 16] // Azure WireServer
        }
        IpAddr::V6(v6) => {
            v6 == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254) // AWS IMDS (IPv6)
                || embedded_ipv4(v6).is_some_and(|v4| is_metadata_ip(IpAddr::V4(v4)))
        }
    }
}

/// 공인 인터넷 주소가 아니면 true (메타데이터 포함).
pub fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || is_metadata_ip(ip)
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10 CGNAT
                || (o[0] == 198 && (o[1] & 0xfe) == 18) // 198.18.0.0/15 벤치마크
                || o[0] >= 240
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = embedded_ipv4(v6) {
                return is_private_ip(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_metadata_ip(ip)
                || (seg[0] & 0xfe00) == 0xfc00 // fc00::/7 고유 로컬
                || (seg[0] & 0xffc0) == 0xfe80 // fe80::/10 링크 로컬
                || (seg[0] == 0x2001 && seg[1] == 0x0db8) // 문서용
        }
    }
}

/// 이 주소로 연결해도 되는지.
pub fn ip_allowed(ip: IpAddr, allow_private: bool) -> bool {
    !is_metadata_ip(ip) && (allow_private || !is_private_ip(ip))
}

/// 스킴과 호스트를 검사한다.
pub fn check_url(url: &Url, allow_private: bool) -> Result<(), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("http/https 만 지원합니다 (받은 스킴: {})", url.scheme()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URL 에 사용자 이름/비밀번호를 넣을 수 없습니다".into());
    }
    let host = url.host_str().unwrap_or("");
    let metadata = || Err(format!("클라우드 메타데이터 주소({host})는 설정과 관계없이 가져올 수 없습니다"));
    let private =
        || Err(format!("내부망 주소({host})는 가져올 수 없습니다. 필요하면 설정 [web] allow_private_hosts = true"));
    let ip = match url.host() {
        None => return Err("URL 에 호스트가 없습니다".into()),
        Some(url::Host::Ipv4(ip)) => IpAddr::V4(ip),
        Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip),
        Some(url::Host::Domain(d)) => {
            let d = d.trim_end_matches('.').to_ascii_lowercase();
            if METADATA_HOSTS.contains(&d.as_str()) {
                return metadata();
            }
            if !allow_private && (d == "localhost" || d.ends_with(".localhost")) {
                return private();
            }
            return Ok(());
        }
    };
    if is_metadata_ip(ip) {
        metadata()
    } else if !allow_private && is_private_ip(ip) {
        private()
    } else {
        Ok(())
    }
}

/// 시스템 리졸버로 해석한 뒤 허용되지 않는 주소를 걸러 낸다. 남는 주소가 없으면 오류.
pub(crate) struct FilteringResolver {
    pub(crate) allow_private: bool,
}

impl Resolve for FilteringResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        let allow_private = self.allow_private;
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let resolved = !addrs.is_empty();
            let ok: Vec<SocketAddr> = addrs.into_iter().filter(|a| ip_allowed(a.ip(), allow_private)).collect();
            if ok.is_empty() && resolved {
                let what = if allow_private { "클라우드 메타데이터" } else { "내부망" };
                return Err(format!("{host} 는 {what} 주소로 해석되어 차단했습니다").into());
            }
            Ok(Box::new(ok.into_iter()) as Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_addresses_are_detected() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "192.168.0.1",
            "172.16.5.5",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "64:ff9b::a00:1",   // NAT64 → 10.0.0.1
            "2002:c0a8:0101::", // 6to4 → 192.168.1.1
        ] {
            assert!(is_private_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111", "2002:0808:0808::"] {
            assert!(!is_private_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn metadata_addresses_are_detected_in_every_form() {
        for ip in [
            "169.254.169.254",
            "169.254.170.2",
            "100.100.100.200",
            "168.63.129.16",
            "fd00:ec2::254",
            "::ffff:169.254.169.254",
            "::169.254.169.254",
            "64:ff9b::a9fe:a9fe",
            "2002:a9fe:a9fe::",
            "2001:0:4136:e378:8000:63bf:5601:5601", // Teredo, 클라이언트 = !5601:5601 = 169.254.169.254
        ] {
            assert!(is_metadata_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["10.0.0.1", "127.0.0.1", "8.8.8.8", "::1"] {
            assert!(!is_metadata_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn url_checks() {
        let check = |s: &str, allow: bool| check_url(&Url::parse(s).unwrap(), allow);
        let ok = |s: &str| check(s, false);
        assert!(ok("https://example.com/a").is_ok());
        assert!(ok("http://localhost:8080").is_err());
        assert!(ok("http://api.localhost").is_err());
        assert!(ok("http://127.0.0.1/").is_err());
        assert!(ok("http://[::1]/").is_err());
        assert!(ok("http://169.254.169.254/latest/meta-data").is_err());
        assert!(ok("file:///etc/passwd").is_err());
        assert!(ok("https://user:pw@example.com").is_err());

        // allow_private_hosts = true: 내부망은 열리지만 메타데이터는 그대로 막힌다.
        assert!(check("http://localhost:1", true).is_ok());
        assert!(check("http://10.0.0.5/", true).is_ok());
        for url in [
            "http://169.254.169.254/latest/meta-data/iam/",
            "http://0xA9FEA9FE/",          // 16진 표기
            "http://2852039166/",          // 10진 표기
            "http://0251.0376.0251.0376/", // 8진 표기
            "http://[::ffff:169.254.169.254]/",
            "http://[fd00:ec2::254]/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://METADATA.GOOGLE.INTERNAL./",
            "http://100.100.100.200/",
        ] {
            let err = check(url, true).unwrap_err();
            assert!(err.contains("메타데이터"), "{url}: {err}");
        }
    }
}
