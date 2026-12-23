//! UMA thread de tempo para o driver inteiro, criada no primeiro uso: prazos de quem espera uma
//! vaga no pool assincrono e de operacoes largadas. Assim nao depende do runtime do programa.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::{io, thread};
use std::time::Instant;

type Key = (Instant, u64);

struct Schedule {
    actions: BTreeMap<Key, Box<dyn FnOnce() + Send>>,
    next: u64,
    running: bool,
    /// Quando a thread acorda sozinha; `None` = so se for chamada.
    wakes_at: Option<Instant>,
}

static SCHEDULE: Mutex<Schedule> =
    Mutex::new(Schedule { actions: BTreeMap::new(), next: 0, running: false, wakes_at: None });
static CHANGED: Condvar = Condvar::new();

fn schedule() -> MutexGuard<'static, Schedule> {
    SCHEDULE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Acao agendada; soltar a cancela.
pub(crate) struct Alarm(Key);

/// Roda `action` na thread de tempo quando chegar `when`. Ela tem de ser rapida e nao bloquear.
/// Erro = o sistema nao deu a thread: o prazo nunca venceria.
pub(crate) fn at(when: Instant, action: impl FnOnce() + Send + 'static) -> io::Result<Alarm> {
    #[cfg(test)]
    if tests::NO_THREAD.get() {
        return Err(io::ErrorKind::OutOfMemory.into());
    }
    let mut schedule = schedule();
    if !schedule.running {
        thread::Builder::new().name("firebirust-tempo".into()).spawn(run)?;
        schedule.running = true;
    }
    let key = (when, schedule.next);
    schedule.next += 1;
    schedule.actions.insert(key, Box::new(action));
    if schedule.wakes_at.is_none_or(|wakes_at| when < wakes_at) {
        CHANGED.notify_one();
    }
    Ok(Alarm(key))
}

impl Drop for Alarm {
    fn drop(&mut self) {
        // A acao e solta depois da trava.
        let _cancelled = schedule().actions.remove(&self.0);
    }
}

fn run() {
    let mut waiting = schedule();
    loop {
        let now = Instant::now();
        waiting.wakes_at = waiting.actions.first_key_value().map(|(key, _)| key.0);
        waiting = match waiting.wakes_at {
            None => CHANGED.wait(waiting).unwrap_or_else(PoisonError::into_inner),
            Some(when) if when > now => {
                CHANGED.wait_timeout(waiting, when - now).unwrap_or_else(PoisonError::into_inner).0
            }
            Some(_) => {
                let due = waiting.actions.pop_first();
                drop(waiting);
                if let Some((_, action)) = due {
                    // Um `panic` ao acordar quem espera nao pode levar os outros prazos junto.
                    let _ = catch_unwind(AssertUnwindSafe(action));
                }
                schedule()
            }
        };
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::mpsc;
    use std::time::Duration;

    thread_local! {
        /// Nesta thread, `at` falha como se o sistema nao desse a thread de tempo.
        pub(crate) static NO_THREAD: Cell<bool> = const { Cell::new(false) };
    }

    #[test]
    fn actions_run_in_order_of_time_and_a_dropped_one_never_runs() {
        let (sender, order) = mpsc::channel();
        let start = Instant::now();
        let after = |ms: u64, name: &'static str| {
            let sender = sender.clone();
            at(start + Duration::from_millis(ms), move || sender.send((name, start.elapsed())).unwrap()).unwrap()
        };
        let _late = after(90, "c");
        let _panics = at(start + Duration::from_millis(20), || panic!("de proposito (teste)"));
        let _early = after(30, "a"); // agendada depois, vence antes
        let cancelled = after(50, "nunca");
        let _middle = after(60, "b");
        drop(cancelled);
        for (name, ms) in [("a", 30), ("b", 60), ("c", 90)] {
            let (got, elapsed) = order.recv_timeout(Duration::from_secs(3)).unwrap();
            assert_eq!(got, name);
            assert!(elapsed >= Duration::from_millis(ms), "{name}: {elapsed:?}");
        }
        assert!(order.try_recv().is_err());
    }
}
