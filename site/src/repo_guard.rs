//! Garde réseau des dépôts git des projets (SSRF) : le serveur ne contacte
//! jamais un hôte interne (loopback, réseaux privés, link-local…), ni à la
//! saisie de l'URL ni au fetch — la vérification porte sur les adresses
//! obtenues après résolution DNS, pas seulement sur le texte de l'URL.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};

/// Hôte et port d'une URL de dépôt : `scheme://[user@]host[:port]/…` ou la
/// forme scp `user@host:chemin`. Les crochets IPv6 sont retirés.
pub fn repo_host(url: &str) -> Option<(String, u16)> {
    let url = url.trim();
    let (host, port) = match url.find("://") {
        Some(i) => {
            let default_port = match url[..i].to_ascii_lowercase().as_str() {
                "https" => 443,
                "http" => 80,
                "ssh" => 22,
                "git" => 9418,
                _ => return None,
            };
            let rest = &url[i + 3..];
            let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
            // Le dernier '@' sépare les identifiants de l'hôte.
            let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
            let (host, port) = match hostport.strip_prefix('[') {
                Some(after) => {
                    let (h, tail) = after.split_once(']')?;
                    (h, if tail.is_empty() { None } else { Some(tail.strip_prefix(':')?) })
                }
                None => match hostport.rsplit_once(':') {
                    Some((h, p)) => (h, Some(p)),
                    None => (hostport, None),
                },
            };
            let port = match port {
                None | Some("") => default_port,
                Some(p) => p.parse().ok()?,
            };
            (host, port)
        }
        None => {
            // Forme scp `[user@]host:chemin` (comme git : l'hôte s'arrête au
            // premier ':' hors crochets ; un '/' avant signifie chemin local).
            let (user_host, bracketed) = match url.find('[') {
                Some(o) => {
                    let c = url[o..].find(']')? + o;
                    if !url[c + 1..].starts_with(':') {
                        return None;
                    }
                    (&url[..o], Some(&url[o + 1..c]))
                }
                None => (url.split_once(':')?.0, None),
            };
            if user_host.contains('/') {
                return None;
            }
            let host = match bracketed {
                Some(h) => h,
                None => user_host.rsplit_once('@').map_or(user_host, |(_, h)| h),
            };
            (host, 22)
        }
    };
    if host.is_empty() || host.contains(['/', '@', '[', ']']) {
        return None;
    }
    Some((host.trim_end_matches('.').to_ascii_lowercase(), port))
}

/// Adresse interne ou non routable publiquement : refusée comme cible.
pub fn is_internal_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_internal_v4(v4),
        IpAddr::V6(v6) => {
            // IPv4 encapsulée (::ffff:a.b.c.d, ::a.b.c.d, NAT64 64:ff9b::/96).
            let s = v6.segments();
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_internal_v4(v4);
            }
            if s[..6] == [0, 0, 0, 0, 0, 0] || s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                let v4 = Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8);
                return v6.is_unspecified() || v6.is_loopback() || is_internal_v4(v4);
            }
            v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00 // unique local fc00::/7
                || (s[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
                || (s[0] & 0xffc0) == 0xfec0 // site-local (obsolète) fec0::/10
                || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
        }
    }
}

fn is_internal_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    ip.is_unspecified()
        || a == 0 // « ce réseau » 0.0.0.0/8
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local() // 169.254.0.0/16 (métadonnées cloud)
        || (a == 100 && (b & 0xc0) == 64) // CGNAT 100.64.0.0/10
        || (a == 192 && b == 0 && ip.octets()[2] == 0) // 192.0.0.0/24
        || (a == 198 && (b & 0xfe) == 18) // benchmark 198.18.0.0/15
        || ip.is_documentation()
        || ip.is_multicast()
        || a >= 240 // réservé + broadcast
}

/// Refuse la liste d'adresses résolues si l'une d'elles est interne (le
/// client pourrait choisir n'importe laquelle).
fn check_addrs(host: &str, addrs: impl IntoIterator<Item = SocketAddr>) -> Result<(), String> {
    let mut any = false;
    for a in addrs {
        any = true;
        if is_internal_ip(a.ip()) {
            return Err(format!("The git host '{host}' points to an internal address ({}).", a.ip()));
        }
    }
    if !any {
        return Err(format!("Could not resolve the git host '{host}'."));
    }
    Ok(())
}

/// Vérification au fetch (bloquante) : l'hôte doit se résoudre et ne
/// pointer que vers des adresses publiques.
pub fn check_repo_host_blocking(url: &str) -> Result<(), String> {
    let (host, port) = repo_host(url).ok_or("Invalid git repository URL.")?;
    let addrs = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("Could not resolve the git host '{host}': {e}"))?;
    check_addrs(&host, addrs)
}

/// Vérification à la saisie : refuse les hôtes internes. Un hôte qui ne se
/// résout pas (encore) est accepté — le fetch refait la vérification.
pub async fn check_repo_host(url: &str) -> Result<(), String> {
    let (host, port) = repo_host(url).ok_or("Invalid git repository URL.")?;
    let resolved = tokio::net::lookup_host((host.as_str(), port)).await;
    match resolved {
        Ok(addrs) => check_addrs(&host, addrs),
        Err(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts() {
        let h = |u: &str| repo_host(u);
        assert_eq!(h("https://github.com/a/b"), Some(("github.com".into(), 443)));
        assert_eq!(h("HTTPS://user:pw@Git.Example.com:8443/a"), Some(("git.example.com".into(), 8443)));
        assert_eq!(h("http://127.0.0.1:3000/x"), Some(("127.0.0.1".into(), 3000)));
        assert_eq!(h("https://[::1]/x"), Some(("::1".into(), 443)));
        assert_eq!(h("https://[::1]:8080/x"), Some(("::1".into(), 8080)));
        assert_eq!(h("ssh://git@host.tld:2222/x"), Some(("host.tld".into(), 2222)));
        assert_eq!(h("git@github.com:a/b.git"), Some(("github.com".into(), 22)));
        assert_eq!(h("git@[fe80::1]:a/b"), Some(("fe80::1".into(), 22)));
        assert_eq!(h("https://a@169.254.169.254@x/"), Some(("x".into(), 443)));
        assert_eq!(h("https://localhost./"), Some(("localhost".into(), 443)));
        assert_eq!(h("git@host:a@b/c"), Some(("host".into(), 22)));
        assert_eq!(h("/local/path"), None);
        assert_eq!(h("ftp://x/"), None);
        assert_eq!(h("https:///x"), None);
        assert_eq!(h("https://x:abc/"), None);
    }

    #[test]
    fn internal_ips() {
        for bad in [
            "127.0.0.1", "127.1.2.3", "10.0.0.1", "172.16.0.1", "172.31.255.255", "192.168.1.1",
            "169.254.169.254", "0.0.0.0", "100.64.0.1", "255.255.255.255", "224.0.0.1",
            "::1", "::", "fe80::1", "fc00::1", "fd12::1", "::ffff:127.0.0.1", "::ffff:169.254.169.254",
            "64:ff9b::a9fe:a9fe", "::127.0.0.1",
        ] {
            assert!(is_internal_ip(bad.parse().unwrap()), "{bad}");
        }
        for ok in ["140.82.112.3", "8.8.8.8", "172.32.0.1", "2606:4700::1111", "::ffff:8.8.8.8"] {
            assert!(!is_internal_ip(ok.parse().unwrap()), "{ok}");
        }
    }

    #[test]
    fn blocking_check_resolves() {
        // Résolution locale (pas de réseau) : nom loopback et formes numériques.
        assert!(check_repo_host_blocking("https://localhost/x").is_err());
        assert!(check_repo_host_blocking("http://127.0.0.1:3003/x").is_err());
        assert!(check_repo_host_blocking("https://2130706433/x").is_err()); // 127.0.0.1 en décimal
        assert!(check_repo_host_blocking("git@10.1.2.3:a/b").is_err());
        assert!(check_repo_host_blocking("https://8.8.8.8/x").is_ok());
    }

    #[tokio::test]
    async fn input_check() {
        assert!(check_repo_host("https://[::1]/x").await.is_err());
        assert!(check_repo_host("https://169.254.169.254/latest").await.is_err());
        assert!(check_repo_host("https://8.8.8.8/x").await.is_ok());
        // Hôte non résolu : accepté à la saisie (le fetch revérifie).
        assert!(check_repo_host("https://nonexistent.invalid/x").await.is_ok());
    }
}
