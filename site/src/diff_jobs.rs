//! Calculs de diff en arrière-plan, suivis par la fenêtre de progression du
//! lien « Diff » : le navigateur démarre un calcul (`POST
//! /tasks/{id}/diff/jobs`), interroge sa progression, peut l'annuler, puis
//! ouvre la page du diff qui reprend le résultat déjà calculé.
//! Registre en mémoire : un calcul non réclamé est oublié (et annulé) après
//! `JOB_TTL`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rand::RngCore;

/// Message d'erreur d'un calcul annulé.
pub const CANCELLED: &str = "Diff cancelled.";

const JOB_TTL: Duration = Duration::from_secs(10 * 60);

/// Étapes du calcul, dans l'ordre.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Stage {
    Waiting = 0,
    Fetching,
    Diffing,
    Quality,
    Security,
    Done,
}

impl Stage {
    fn from_u8(v: u8) -> Stage {
        match v {
            0 => Stage::Waiting,
            1 => Stage::Fetching,
            2 => Stage::Diffing,
            3 => Stage::Quality,
            4 => Stage::Security,
            _ => Stage::Done,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Stage::Waiting => "Waiting for another diff of this project…",
            Stage::Fetching => "Fetching the repository…",
            Stage::Diffing => "Comparing files…",
            Stage::Quality => "Analyzing code quality…",
            Stage::Security => "Scanning for security issues…",
            Stage::Done => "Opening the diff…",
        }
    }

    /// Part de la barre (en ‰) couverte au début et à la fin de l'étape.
    fn span(self) -> (u32, u32) {
        match self {
            Stage::Waiting => (0, 0),
            Stage::Fetching => (0, 500),
            Stage::Diffing => (500, 850),
            Stage::Quality => (850, 950),
            Stage::Security => (950, 1000),
            Stage::Done => (1000, 1000),
        }
    }
}

/// Progression partagée entre le calcul (thread bloquant) et les requêtes
/// de suivi ; porte aussi la demande d'annulation.
#[derive(Default)]
pub struct Progress {
    stage: AtomicU8,
    permille: AtomicU32,
    cancelled: AtomicBool,
}

impl Progress {
    /// Passe à `stage`, avancée de `frac` (0..=1) dans l'étape. La barre ne
    /// recule jamais.
    pub fn set(&self, stage: Stage, frac: f32) {
        let (from, to) = stage.span();
        let p = from + ((to - from) as f32 * frac.clamp(0.0, 1.0)) as u32;
        self.stage.fetch_max(stage as u8, Ordering::Relaxed);
        self.permille.fetch_max(p, Ordering::Relaxed);
    }

    pub fn stage(&self) -> Stage {
        Stage::from_u8(self.stage.load(Ordering::Relaxed))
    }

    pub fn percent(&self) -> u32 {
        self.permille.load(Ordering::Relaxed) / 10
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    /// `Err(CANCELLED)` si le calcul a été annulé : à appeler entre deux
    /// étapes, avec `?`.
    pub fn check(&self) -> Result<(), String> {
        if self.is_cancelled() {
            Err(CANCELLED.to_string())
        } else {
            Ok(())
        }
    }
}

/// Un calcul lancé par un utilisateur pour une tâche ; `T` = résultat.
pub struct Job<T> {
    user_id: i64,
    task_id: i64,
    created: Instant,
    pub progress: Arc<Progress>,
    result: Mutex<Option<T>>,
}

impl<T> Job<T> {
    pub fn finish(&self, result: T) {
        *self.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
    }

    pub fn is_done(&self) -> bool {
        self.result.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }
}

/// Registre des calculs en cours ou terminés, par identifiant aléatoire.
pub struct Registry<T> {
    jobs: Mutex<HashMap<String, Arc<Job<T>>>>,
}

impl<T> Default for Registry<T> {
    fn default() -> Self {
        Registry { jobs: Mutex::new(HashMap::new()) }
    }
}

impl<T> Registry<T> {
    /// Nouveau calcul : les calculs expirés sont oubliés, ainsi que celui
    /// déjà lancé par l'utilisateur pour la même tâche (annulés tous deux).
    pub fn start(&self, user_id: i64, task_id: i64) -> (String, Arc<Job<T>>) {
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        jobs.retain(|_, j| {
            let keep = j.created.elapsed() < JOB_TTL && !(j.user_id == user_id && j.task_id == task_id);
            if !keep {
                j.progress.cancel();
            }
            keep
        });
        let mut bytes = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut bytes);
        let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let job = Arc::new(Job {
            user_id,
            task_id,
            created: Instant::now(),
            progress: Arc::new(Progress::default()),
            result: Mutex::new(None),
        });
        jobs.insert(id.clone(), job.clone());
        (id, job)
    }

    /// Le calcul `id`, s'il appartient à cet utilisateur et à cette tâche.
    pub fn get(&self, id: &str, user_id: i64, task_id: i64) -> Option<Arc<Job<T>>> {
        let jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        jobs.get(id).filter(|j| j.user_id == user_id && j.task_id == task_id).cloned()
    }

    /// Annule le calcul et l'oublie.
    pub fn cancel(&self, id: &str, user_id: i64, task_id: i64) {
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if jobs.get(id).is_some_and(|j| j.user_id == user_id && j.task_id == task_id) {
            if let Some(j) = jobs.remove(id) {
                j.progress.cancel();
            }
        }
    }

    /// Résultat du calcul s'il est terminé ; le calcul est alors oublié
    /// (un résultat ne sert qu'une fois).
    pub fn take(&self, id: &str, user_id: i64, task_id: i64) -> Option<T> {
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        let job = jobs.get(id).filter(|j| j.user_id == user_id && j.task_id == task_id)?;
        let result = job.result.lock().unwrap_or_else(|e| e.into_inner()).take()?;
        jobs.remove(id);
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_follows_stages_and_never_goes_back() {
        let p = Progress::default();
        assert_eq!((p.stage(), p.percent()), (Stage::Waiting, 0));
        p.set(Stage::Fetching, 0.5);
        assert_eq!((p.stage(), p.percent()), (Stage::Fetching, 25));
        p.set(Stage::Fetching, 0.2);
        assert_eq!(p.percent(), 25);
        p.set(Stage::Diffing, 1.0);
        assert_eq!((p.stage(), p.percent()), (Stage::Diffing, 85));
        p.set(Stage::Done, 1.0);
        assert_eq!(p.percent(), 100);
        assert!(p.check().is_ok());
        p.cancel();
        assert_eq!(p.check(), Err(CANCELLED.to_string()));
    }

    #[test]
    fn jobs_are_private_single_use_and_replaced() {
        let reg: Registry<u32> = Registry::default();
        let (id, job) = reg.start(1, 10);
        assert!(reg.get(&id, 2, 10).is_none());
        assert!(reg.get(&id, 1, 11).is_none());
        assert!(reg.take(&id, 1, 10).is_none());
        job.finish(42);
        assert!(job.is_done());
        assert_eq!(reg.take(&id, 2, 10), None);
        assert_eq!(reg.take(&id, 1, 10), Some(42));
        assert_eq!(reg.take(&id, 1, 10), None);

        // Relancer pour la même tâche annule le calcul précédent.
        let (first, first_job) = reg.start(1, 10);
        let (second, _) = reg.start(1, 10);
        assert!(first_job.progress.is_cancelled());
        assert!(reg.get(&first, 1, 10).is_none());
        assert!(reg.get(&second, 1, 10).is_some());

        reg.cancel(&second, 2, 10);
        assert!(reg.get(&second, 1, 10).is_some());
        reg.cancel(&second, 1, 10);
        assert!(reg.get(&second, 1, 10).is_none());
    }
}
