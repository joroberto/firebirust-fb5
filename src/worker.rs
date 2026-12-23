//! Motor da versao assincrona: cada `ConnectionAsync` tem UMA thread, dona de uma [`Connection`]
//! sincrona, que executa os pedidos na ordem de chegada. Quem chama so espera um aviso (`Waker`): a
//! thread do runtime nunca toca na rede, e qualquer runtime serve.
//!
//! Uma future largada nunca desalinha o fio: a thread termina de ler a resposta e, se a operacao
//! criou algo (statement, transacao, conexao), desfaz antes de atender o proximo pedido.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{Shutdown, TcpStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

use super::connection::Connection;
use super::error::Error;
use super::statement::StatementState;
use super::timer::{self, Alarm};

/// Quanto uma operacao largada ainda pode levar, sem `socket_timeout` na conexao.
const ABANDON_LIMIT: Duration = Duration::from_secs(30);

pub(crate) fn abandon_limit(options: &HashMap<String, String>) -> Duration {
    let configured = options.get("socket_timeout").and_then(|v| v.parse().ok()).filter(|v| *v > 0);
    configured.map_or(ABANDON_LIMIT, Duration::from_secs)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Acorda quem espera. Chamado sempre sem trava nenhuma: isto roda codigo do runtime, que pode
/// voltar ao driver na hora. Um `panic` dele nao pode levar junto a conexao nem quem mais espera.
pub(crate) fn wake(waker: Option<Waker>) {
    if let Some(waker) = waker {
        let _ = catch_unwind(AssertUnwindSafe(|| waker.wake()));
    }
}

/// Resposta de um metodo assincrono. Nada e enviado antes do primeiro `.await`; largada no meio, a
/// conexao continua boa para o proximo comando. Um comando com autocommit largado e desfeito, a nao
/// ser que o commit ja tivesse saido: ai pode ter sido confirmado.
#[must_use = "nada acontece sem `.await`"]
pub struct Pending<'conn, T>(Pin<Box<dyn Future<Output = T> + Send + 'conn>>);

impl<'conn, T> Pending<'conn, T> {
    pub(crate) fn new(future: impl Future<Output = T> + Send + 'conn) -> Self {
        Pending(Box::pin(future))
    }
}

impl<T> Future for Pending<'_, T> {
    type Output = T;
    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<T> {
        self.0.as_mut().poll(context)
    }
}

/// Derruba o socket e acorda quem estiver preso nele, em qualquer ponta.
fn cut_socket(stream: &TcpStream) {
    let _ = stream.shutdown(Shutdown::Both);
    // No Windows isso so vale para as proximas leituras; a que ja espera continua esperando.
    #[cfg(windows)]
    {
        use std::os::windows::io::{AsRawSocket, RawSocket};
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CancelIoEx(file: RawSocket, overlapped: *mut std::ffi::c_void) -> i32;
        }
        // SAFETY: o socket esta aberto (emprestado aqui) e o ponteiro nulo pede para cancelar todas
        // as operacoes pendentes dele. Falha = nao havia nenhuma.
        unsafe { CancelIoEx(stream.as_raw_socket(), std::ptr::null_mut()) };
    }
}

/// O que se sabe da thread do lado de fora.
pub(crate) struct Life {
    state: Mutex<LifeState>,
    broken: AtomicBool,
    limit: Duration,
    calls: AtomicU64,
}

struct LifeState {
    /// Numero da chamada em curso; 0 = nenhuma.
    running: u64,
    /// Prazo da chamada em curso, depois de largada.
    alarm: Option<Alarm>,
    /// O socket da conexao: derruba-lo acorda a thread presa numa leitura.
    stream: Option<Arc<TcpStream>>,
    /// O socket foi derrubado (ou sera, assim que abrir). Nao tem volta.
    cut: bool,
}

impl LifeState {
    fn cut(&mut self) {
        self.cut = true;
        if let Some(stream) = &self.stream {
            cut_socket(stream);
        }
    }
}

impl Life {
    fn new(limit: Duration) -> Arc<Life> {
        Arc::new(Life {
            state: Mutex::new(LifeState { running: 0, alarm: None, stream: None, cut: false }),
            broken: AtomicBool::new(false),
            limit,
            calls: AtomicU64::new(0),
        })
    }

    pub(crate) fn is_broken(&self) -> bool {
        self.broken.load(Ordering::SeqCst)
    }

    fn next_call(&self) -> u64 {
        self.calls.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// O TCP abriu: dai em diante uma operacao largada pode ser interrompida.
    pub(crate) fn publish(&self, stream: &Arc<TcpStream>) {
        let mut state = lock(&self.state);
        state.stream = Some(stream.clone());
        if state.cut {
            state.cut();
        }
    }

    fn begin(&self, call: u64) {
        lock(&self.state).running = call;
    }

    /// Trabalho que ninguem espera: ja comeca com o prazo das operacoes largadas.
    fn begin_unattended(self: &Arc<Self>) {
        let call = self.next_call();
        self.begin(call);
        self.abandon(call);
    }

    /// `false` = o socket foi derrubado, mesmo que a chamada tenha acabado sem notar.
    fn end(&self) -> bool {
        let mut state = lock(&self.state);
        state.running = 0;
        state.alarm = None;
        !state.cut
    }

    /// Ninguem mais espera a chamada. Se ela esta em curso, tem ate o prazo para acabar; se ainda
    /// esta na fila, a thread nem a comeca.
    fn abandon(self: &Arc<Self>, call: u64) {
        let mut state = lock(&self.state);
        if state.running != call {
            return;
        }
        // Sem `when`, o prazo e tao longe que nunca vence.
        let Some(when) = Instant::now().checked_add(self.limit) else { return };
        let life = Arc::downgrade(self);
        let alarm = timer::at(when, move || {
            if let Some(life) = life.upgrade() {
                life.cut(call);
            }
        });
        match alarm {
            Ok(alarm) => state.alarm = Some(alarm),
            Err(_) => state.cut(), // sem quem conte o prazo, ele vence ja
        }
    }

    fn cut(&self, call: u64) {
        let mut state = lock(&self.state);
        if state.running == call {
            state.cut();
        }
    }
}

/// Fim da thread, por qualquer caminho.
struct Ending(Arc<Life>);

impl Drop for Ending {
    fn drop(&mut self) {
        self.0.broken.store(true, Ordering::SeqCst);
        // A outra ponta tambem fecha, senao o servidor nao veria o fim da conexao.
        lock(&self.0.state).stream = None;
    }
}

enum Outcome<T> {
    Waiting(Option<Waker>),
    Ready(T),
    /// A thread acabou antes de responder.
    Lost,
    /// Retirado, ou largado por quem esperava.
    Gone,
}

struct Slot<T> {
    outcome: Mutex<Outcome<T>>,
    abandoned: Arc<AtomicBool>,
}

/// Ponta da thread: entrega o resultado, ou avisa que ele nao vem se for solta antes.
struct Filler<T> {
    slot: Arc<Slot<T>>,
    life: Arc<Life>,
}

impl<T> Filler<T> {
    fn abandoned(&self) -> bool {
        self.slot.abandoned.load(Ordering::SeqCst)
    }

    /// Devolve o valor se ninguem mais o espera.
    fn fill(self, value: T) -> Option<T> {
        let mut outcome = lock(&self.slot.outcome);
        if matches!(*outcome, Outcome::Gone) {
            return Some(value);
        }
        let previous = std::mem::replace(&mut *outcome, Outcome::Ready(value));
        drop(outcome);
        if let Outcome::Waiting(waker) = previous {
            wake(waker);
        }
        None
    }
}

impl<T> Drop for Filler<T> {
    fn drop(&mut self) {
        let mut outcome = lock(&self.slot.outcome);
        if let Outcome::Waiting(waker) = &mut *outcome {
            let waker = waker.take();
            self.life.broken.store(true, Ordering::SeqCst);
            *outcome = Outcome::Lost;
            drop(outcome);
            wake(waker);
        }
    }
}

fn lost() -> Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, "a thread da conexao terminou antes de responder").into()
}

type Job = Box<dyn FnOnce(&mut Worker) + Send>;
/// Desfaz o que uma chamada criou e ninguem recebeu.
type Discard<T> = fn(T, &mut Worker);

/// Uma chamada a thread. Comeca no primeiro `poll`.
pub(crate) struct Call<T: Send + 'static> {
    launch: Option<Box<dyn FnOnce(Filler<T>) + Send>>,
    slot: Arc<Slot<T>>,
    life: Arc<Life>,
    number: u64,
    discard: Option<(Sender<Job>, Discard<T>)>,
}

impl<T: Send + 'static> Call<T> {
    fn new(
        life: Arc<Life>,
        discard: Option<(Sender<Job>, Discard<T>)>,
        launch: impl FnOnce(Filler<T>, u64) + Send + 'static,
    ) -> Call<T> {
        let number = life.next_call();
        Call {
            launch: Some(Box::new(move |filler| launch(filler, number))),
            slot: Arc::new(Slot { outcome: Mutex::new(Outcome::Waiting(None)), abandoned: Arc::default() }),
            life,
            number,
            discard,
        }
    }
}

impl<T: Send + 'static> Future for Call<T> {
    type Output = Result<T, Error>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        if let Some(launch) = self.launch.take() {
            launch(Filler { slot: self.slot.clone(), life: self.life.clone() });
        }
        // Copiar e soltar um aviso tambem roda codigo do runtime: fora da trava.
        let waker = context.waker().clone();
        let mut outcome = lock(&self.slot.outcome);
        match std::mem::replace(&mut *outcome, Outcome::Gone) {
            Outcome::Waiting(_previous) => {
                *outcome = Outcome::Waiting(Some(waker));
                drop(outcome);
                Poll::Pending
            }
            Outcome::Ready(value) => Poll::Ready(Ok(value)),
            Outcome::Lost | Outcome::Gone => Poll::Ready(Err(lost())),
        }
    }
}

impl<T: Send + 'static> Drop for Call<T> {
    fn drop(&mut self) {
        if self.launch.is_some() {
            return;
        }
        self.slot.abandoned.store(true, Ordering::SeqCst);
        let outcome = std::mem::replace(&mut *lock(&self.slot.outcome), Outcome::Gone);
        match outcome {
            Outcome::Waiting(_) => self.life.abandon(self.number),
            Outcome::Ready(value) => {
                // Pronto e nunca retirado: a limpeza entra na fila antes de quem chamou poder pedir
                // outra coisa a conexao, que esta chamada ainda tem emprestada.
                if let Some((queue, discard)) = self.discard.take() {
                    let _ = queue.send(Box::new(move |worker| worker.undelivered(|worker| discard(value, worker))));
                }
            }
            Outcome::Lost | Outcome::Gone => {}
        }
    }
}

/// Acesso a thread de uma conexao. Quando a ultima copia e solta, a thread atende o que ja estava
/// na fila, desliga do servidor e termina.
#[derive(Clone)]
pub(crate) struct Handle {
    queue: Sender<Job>,
    life: Arc<Life>,
}

impl Handle {
    pub(crate) fn is_broken(&self) -> bool {
        self.life.is_broken()
    }

    pub(crate) fn call<T: Send + 'static>(&self, operation: impl FnOnce(&mut Worker) -> T + Send + 'static) -> Call<T> {
        self.call_creating(operation, |value, _| drop(value))
    }

    /// Como `call`, para operacao que cria algo: `discard` o desfaz se ninguem o receber.
    pub(crate) fn call_creating<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Worker) -> T + Send + 'static,
        discard: Discard<T>,
    ) -> Call<T> {
        let queue = self.queue.clone();
        Call::new(self.life.clone(), Some((self.queue.clone(), discard)), move |filler, number| {
            let job: Job = Box::new(move |worker| {
                worker.life.begin(number);
                let value = (!filler.abandoned()).then(|| {
                    worker.conn.begin_interruptible(filler.slot.abandoned.clone());
                    let value = operation(worker);
                    worker.conn.end_interruptible();
                    value
                });
                // Antes do aviso: quem recebe a resposta ja encontra `is_broken` certo.
                worker.end_call();
                if let Some(orphan) = value.and_then(|value| filler.fill(value)) {
                    worker.undelivered(|worker| discard(orphan, worker));
                }
            });
            // Thread ja encerrada: o pedido volta e e solto, o que avisa quem espera.
            let _ = queue.send(job);
        })
    }

    /// Limpeza sem resposta, na ordem da fila e com prazo. `then` recebe se a conexao ainda serve.
    pub(crate) fn later(
        &self,
        cleanup: impl FnOnce(&mut Worker) + Send + 'static,
        then: impl FnOnce(bool) + Send + 'static,
    ) {
        let _ = self.queue.send(Box::new(move |worker| {
            worker.unattended(cleanup);
            then(!worker.conn.is_broken());
        }));
    }
}

/// Abre uma conexao na thread dela. `open` recebe onde publicar o socket assim que o TCP abrir. O
/// resultado e o que `wrap` fizer da conexao; se ninguem mais o espera, e solto.
pub(crate) fn start<T: Send + 'static>(
    limit: Duration,
    open: impl FnOnce(&Life) -> Result<Connection, Error> + Send + 'static,
    wrap: impl FnOnce(Handle) -> T + Send + 'static,
) -> Call<Result<T, Error>> {
    let life = Life::new(limit);
    Call::new(life.clone(), None, move |filler, number| {
        // Sem thread, o pedido e solto junto com a funcao, o que avisa quem espera.
        let _ = thread::Builder::new()
            .name("firebirust".into())
            .spawn(move || serve(life, number, open, wrap, filler));
    })
}

fn serve<T>(
    life: Arc<Life>,
    number: u64,
    open: impl FnOnce(&Life) -> Result<Connection, Error>,
    wrap: impl FnOnce(Handle) -> T,
    filler: Filler<Result<T, Error>>,
) {
    let _ending = Ending(life.clone());
    life.begin(number);
    if filler.abandoned() {
        return;
    }
    let conn = match open(&life) {
        Ok(conn) => conn,
        Err(e) => {
            drop(wrap); // a vaga do pool volta antes de quem espera ver o erro
            filler.fill(Err(e));
            return;
        }
    };
    let (queue, jobs) = mpsc::channel::<Job>();
    let mut worker =
        Worker { conn, life: life.clone(), statements: HashMap::new(), transactions: HashMap::new(), last_id: 0 };
    worker.end_call();
    // Se ninguem mais espera a conexao e ela nao vai para um pool, a fila fecha aqui mesmo e o laco
    // nem comeca.
    drop(filler.fill(Ok(wrap(Handle { queue, life: life.clone() }))));
    for job in jobs {
        job(&mut worker);
        life.broken.store(worker.conn.is_broken(), Ordering::SeqCst);
    }
    life.begin_unattended();
    drop(worker); // desliga do servidor
    life.end();
}

/// O que a thread guarda. Statements e transacoes sao conhecidos do lado de fora por numeros que
/// nunca se repetem (os handles do servidor se repetem).
pub(crate) struct Worker {
    pub(crate) conn: Connection,
    life: Arc<Life>,
    statements: HashMap<u64, StatementState>,
    transactions: HashMap<u64, i32>,
    last_id: u64,
}

impl Worker {
    fn end_call(&mut self) {
        if !self.life.end() {
            self.conn.mark_broken();
        }
        self.life.broken.store(self.conn.is_broken(), Ordering::SeqCst);
    }

    /// Trabalho que ninguem espera, com o prazo das operacoes largadas.
    fn unattended(&mut self, work: impl FnOnce(&mut Worker)) {
        self.life.begin_unattended();
        work(self);
        self.end_call();
    }

    /// O resultado do ultimo comando nao chegou a quem o pediu.
    fn undelivered(&mut self, discard: impl FnOnce(&mut Worker)) {
        self.unattended(|worker| {
            discard(worker);
            worker.conn.result_was_lost();
        });
    }

    fn next_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    pub(crate) fn keep_statement(&mut self, statement: StatementState) -> u64 {
        let id = self.next_id();
        self.statements.insert(id, statement);
        id
    }

    pub(crate) fn statement(&mut self, id: u64) -> (&Connection, &mut StatementState) {
        let statement = self.statements.get_mut(&id).expect("so quem tem o statement o solta");
        (&self.conn, statement)
    }

    pub(crate) fn drop_statement(&mut self, id: u64) {
        if let Some(statement) = self.statements.remove(&id) {
            statement.release(&self.conn);
        }
    }

    pub(crate) fn begin(&mut self, begin: impl FnOnce(&mut Connection) -> Result<i32, Error>) -> Result<u64, Error> {
        let handle = begin(&mut self.conn)?;
        let id = self.next_id();
        self.transactions.insert(id, handle);
        Ok(id)
    }

    /// Handle da transacao `id`; `None` = a padrao da conexao.
    pub(crate) fn transaction(&self, id: Option<u64>) -> Result<Option<i32>, Error> {
        let ended = || io::Error::new(io::ErrorKind::InvalidInput, "a transacao ja foi encerrada").into();
        id.map(|id| self.transactions.get(&id).copied().ok_or_else(ended)).transpose()
    }

    /// Sai do mapa assim que o servidor confirma: dai em diante o handle pode ser de outra.
    pub(crate) fn end_transaction(&mut self, id: u64, commit: bool) -> Result<(), Error> {
        if let Some(handle) = self.transaction(Some(id))? {
            if commit {
                self.conn._commit_final(handle)?;
            } else {
                self.conn._rollback_final(handle)?;
            }
        }
        self.transactions.remove(&id);
        Ok(())
    }

    /// Transacao solta sem commit nem rollback; ja encerrada, nada.
    pub(crate) fn drop_transaction(&mut self, id: u64) {
        if let Some(handle) = self.transactions.remove(&id) {
            self.conn.drop_transaction(handle);
        }
    }

    /// Solta tudo o que ficou aberto. O que nao der para confirmar inutiliza a conexao.
    pub(crate) fn reset(&mut self) {
        for (_, statement) in self.statements.drain() {
            statement.release(&self.conn);
        }
        for (_, handle) in self.transactions.drain() {
            self.conn.drop_transaction(handle);
        }
        self.conn.reset_default_for_pool();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Depois de um `panic` nao se sabe em que ponto do fio a conversa parou, e outro `panic` ao
        // continua-la derrubaria o programa inteiro.
        if thread::panicking() {
            self.conn.mark_broken();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Weak;
    use std::task::Wake;

    /// O prazo que venceu junto com o fim da chamada nao derruba a chamada seguinte.
    #[test]
    fn a_late_deadline_does_not_cut_the_next_call() {
        let life = Life::new(Duration::ZERO);
        life.begin(2);
        life.cut(1);
        assert!(life.end());
        life.begin(3);
        life.cut(3);
        assert!(!life.end());
    }

    /// Sem a thread de tempo ninguem contaria o prazo: ele vence na hora.
    #[test]
    fn without_a_clock_the_abandoned_call_is_cut_at_once() {
        timer::tests::NO_THREAD.set(true);
        let life = Life::new(Duration::from_secs(60));
        life.begin(1);
        life.abandon(1);
        assert!(!life.end());
    }

    /// `panic` na thread da conexao e, por cima, no aviso: o programa nao pode ser abortado.
    #[test]
    fn a_waker_that_panics_during_a_panic_does_not_abort_the_program() {
        struct Panics;
        impl Wake for Panics {
            fn wake(self: Arc<Self>) {
                panic!("de proposito (teste): aviso");
            }
        }
        let life = Life::new(Duration::ZERO);
        let slot = Arc::new(Slot::<()> { outcome: Mutex::new(Outcome::Waiting(None)), abandoned: Arc::default() });
        *lock(&slot.outcome) = Outcome::Waiting(Some(Waker::from(Arc::new(Panics))));
        let filler = Filler { slot: slot.clone(), life };
        let thread = thread::spawn(move || {
            let _filler = filler;
            panic!("de proposito (teste): thread");
        });
        assert!(thread.join().is_err());
        assert!(matches!(*lock(&slot.outcome), Outcome::Lost));
    }

    /// Quem acorda com a thread perdida ja encontra a conexao marcada como quebrada.
    #[test]
    fn the_connection_is_already_broken_when_the_caller_wakes_up() {
        struct Look(Weak<Life>, AtomicBool);
        impl Wake for Look {
            fn wake(self: Arc<Self>) {
                self.1.store(self.0.upgrade().unwrap().is_broken(), Ordering::SeqCst);
            }
        }
        let life = Life::new(Duration::ZERO);
        let slot = Arc::new(Slot::<()> { outcome: Mutex::new(Outcome::Waiting(None)), abandoned: Arc::default() });
        let look = Arc::new(Look(Arc::downgrade(&life), AtomicBool::new(false)));
        *lock(&slot.outcome) = Outcome::Waiting(Some(Waker::from(look.clone())));
        drop(Filler { slot: slot.clone(), life: life.clone() });
        assert!(look.1.load(Ordering::SeqCst));
        assert!(matches!(*lock(&slot.outcome), Outcome::Lost));
    }
}
