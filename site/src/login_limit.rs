//! Limite des tentatives de connexion (anti brute force) : au plus
//! `MAX_FAILURES` échecs par fenêtre glissante de `WINDOW`, comptés à la fois
//! par adresse IP et par compte. Au-delà, `/login` refuse sans même vérifier
//! le mot de passe (pas de calcul Argon2).
//!
//! L'état est en mémoire : il est perdu au redémarrage, ce qui est acceptable
//! (la fenêtre n'est que de 15 minutes).

use axum::http::HeaderMap;
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const MAX_FAILURES: usize = 10;
pub const WINDOW: Duration = Duration::from_secs(15 * 60);

/// Message affiché quand la limite est atteinte.
pub const LOCKED_MESSAGE: &str =
    "Too many failed login attempts. Please try again in 15 minutes.";

/// Clé de comptage des échecs.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub enum Key {
    Ip(IpAddr),
    /// Compte existant (par id : le nom et l'e-mail partagent le compteur).
    Account(i64),
    /// Identifiant ne correspondant à aucun compte (normalisé en minuscules) :
    /// compté aussi, pour que le blocage ne révèle pas quels comptes existent.
    Unknown(String),
}

#[derive(Default)]
pub struct LoginLimiter {
    failures: Mutex<HashMap<Key, VecDeque<Instant>>>,
}

impl LoginLimiter {
    /// Vrai si l'une des clés a atteint la limite d'échecs dans la fenêtre.
    pub fn is_locked(&self, keys: &[Key]) -> bool {
        self.is_locked_at(keys, Instant::now())
    }

    /// Enregistre un échec pour chacune des clés.
    pub fn record_failure(&self, keys: &[Key]) {
        self.record_failure_at(keys, Instant::now())
    }

    /// Connexion réussie : remet à zéro le compteur du compte. Celui de l'IP
    /// est conservé (sinon un attaquant n'aurait qu'à se connecter à son
    /// propre compte entre deux salves pour remettre son IP à zéro).
    pub fn record_success(&self, account: i64) {
        self.failures.lock().unwrap().remove(&Key::Account(account));
    }

    fn is_locked_at(&self, keys: &[Key], now: Instant) -> bool {
        let mut map = self.failures.lock().unwrap();
        keys.iter().any(|k| match map.get_mut(k) {
            Some(q) => {
                prune(q, now);
                q.len() >= MAX_FAILURES
            }
            None => false,
        })
    }

    fn record_failure_at(&self, keys: &[Key], now: Instant) {
        let mut map = self.failures.lock().unwrap();
        // Purge globale des entrées expirées : la mémoire reste bornée par le
        // nombre de clés actives sur les 15 dernières minutes.
        map.retain(|_, q| {
            prune(q, now);
            !q.is_empty()
        });
        for k in keys {
            let q = map.entry(k.clone()).or_default();
            q.push_back(now);
            // Inutile de garder plus que la limite.
            while q.len() > MAX_FAILURES {
                q.pop_front();
            }
        }
    }
}

fn prune(q: &mut VecDeque<Instant>, now: Instant) {
    while q.front().is_some_and(|t| now.duration_since(*t) >= WINDOW) {
        q.pop_front();
    }
}

/// Clé de compte pour un identifiant saisi (`uid` s'il désigne un compte).
pub fn account_key(uid: Option<i64>, identifier: &str) -> Key {
    match uid {
        Some(id) => Key::Account(id),
        None => Key::Unknown(identifier.trim().to_lowercase().chars().take(256).collect()),
    }
}

/// Adresse IP du client. Le site écoute par défaut sur 127.0.0.1 derrière un
/// reverse proxy : quand la connexion vient de la boucle locale, l'adresse est
/// celle transmise par le proxy (dernière entrée de `X-Forwarded-For`, la
/// seule ajoutée par lui, sinon `X-Real-IP`). Pour une connexion directe, les
/// en-têtes sont ignorés (ils seraient falsifiables).
pub fn client_ip(peer: SocketAddr, headers: &HeaderMap) -> IpAddr {
    let peer_ip = peer.ip().to_canonical();
    if !peer_ip.is_loopback() {
        return peer_ip;
    }
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let forwarded = header("x-forwarded-for")
        .and_then(|v| v.rsplit(',').next())
        .or_else(|| header("x-real-ip"));
    forwarded
        .and_then(|v| v.trim().parse::<IpAddr>().ok())
        .map(|ip| ip.to_canonical())
        .unwrap_or(peer_ip)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> Key {
        Key::Ip(s.parse().unwrap())
    }

    #[test]
    fn locks_after_max_failures_and_unlocks_after_the_window() {
        let l = LoginLimiter::default();
        let t0 = Instant::now();
        let keys = [ip("1.2.3.4"), Key::Account(1)];
        for i in 0..MAX_FAILURES {
            assert!(!l.is_locked_at(&keys, t0), "locked after {i} failures");
            l.record_failure_at(&keys, t0);
        }
        assert!(l.is_locked_at(&keys, t0));
        // L'IP seule, ou le compte seul, suffit à bloquer.
        assert!(l.is_locked_at(&[ip("1.2.3.4"), Key::Account(2)], t0));
        assert!(l.is_locked_at(&[ip("5.6.7.8"), Key::Account(1)], t0));
        assert!(!l.is_locked_at(&[ip("5.6.7.8"), Key::Account(2)], t0));
        // Fenêtre glissante.
        assert!(l.is_locked_at(&keys, t0 + WINDOW - Duration::from_secs(1)));
        assert!(!l.is_locked_at(&keys, t0 + WINDOW));
    }

    #[test]
    fn success_resets_the_account_but_not_the_ip() {
        let l = LoginLimiter::default();
        let t0 = Instant::now();
        for _ in 0..MAX_FAILURES {
            l.record_failure_at(&[ip("1.2.3.4"), Key::Account(1)], t0);
        }
        l.record_success(1);
        assert!(!l.is_locked_at(&[Key::Account(1)], t0));
        assert!(l.is_locked_at(&[ip("1.2.3.4")], t0));
    }

    #[test]
    fn expired_entries_are_purged() {
        let l = LoginLimiter::default();
        let t0 = Instant::now();
        l.record_failure_at(&[ip("1.2.3.4"), Key::Unknown("x".into())], t0);
        l.record_failure_at(&[ip("5.6.7.8")], t0 + WINDOW);
        assert_eq!(l.failures.lock().unwrap().len(), 1);
    }

    #[test]
    fn unknown_identifiers_are_normalized() {
        assert_eq!(account_key(None, " Bob@X "), Key::Unknown("bob@x".into()));
        assert_eq!(account_key(Some(3), "bob"), Key::Account(3));
    }

    #[test]
    fn client_ip_trusts_proxy_headers_only_from_loopback() {
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", "6.6.6.6, 9.9.9.9".parse().unwrap());
        let local: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let remote: SocketAddr = "8.8.8.8:5000".parse().unwrap();
        // Seule la dernière entrée (ajoutée par le proxy) est fiable.
        assert_eq!(client_ip(local, &h), "9.9.9.9".parse::<IpAddr>().unwrap());
        assert_eq!(client_ip(remote, &h), "8.8.8.8".parse::<IpAddr>().unwrap());
        let mut h = HeaderMap::new();
        h.insert("x-real-ip", "9.9.9.9".parse().unwrap());
        assert_eq!(client_ip(local, &h), "9.9.9.9".parse::<IpAddr>().unwrap());
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", "garbage".parse().unwrap());
        assert_eq!(client_ip(local, &h), "127.0.0.1".parse::<IpAddr>().unwrap());
        assert_eq!(client_ip(local, &HeaderMap::new()), "127.0.0.1".parse::<IpAddr>().unwrap());
    }
}
