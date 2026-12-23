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

/// Resposta de um metodo assincrono. Nada e enviado antes do primeiro `.await`; largada no meio, a
/// operacao pode ou nao ter acontecido no servidor, e a conexao continua boa para o proximo
/// comando.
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
    /// Outra ponta do mesmo socket: derruba-lo acorda a thread presa numa leitura.
    stream: Option<TcpStream>,
    cut: bool,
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
    pub(crate) fn publish(&self, stream: &TcpStream) {
        let mut state = lock(&self.state);
        if state.cut {
            cut_socket(stream);
        }
        state.stream = stream.try_clone().ok();
    }

    fn begin(&self, call: u64) {
        lock(&self.state).running = call;
    }

    fn end(&self) {
        let mut state = lock(&self.state);
        state.running = 0;
        state.alarm = None;
    }

    /// Ninguem mais espera a chamada. Se ela esta em curso, tem ate o prazo para acabar; se ainda
    /// esta na fila, a thread nem a comeca.
    fn abandon(self: &Arc<Self>, call: u64) {
        let mut state = lock(&self.state);
        if state.running == call {
            let life = Arc::downgrade(self);
            state.alarm = Some(timer::at(Instant::now() + self.limit, move || {
                if let Some(life) = life.upgrade() {
                    life.cut(call);
                }
            }));
        }
    }

    fn cut(&self, call: u64) {
        let mut state = lock(&self.state);
        if state.running != call {
            return;
        }
        state.cut = true;
        if let Some(stream) = &state.stream {
            cut_socket(stream);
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
        if let Outcome::Waiting(Some(waker)) = previous {
            waker.wake();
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
            if let Some(waker) = waker {
                waker.wake();
            }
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
        let mut outcome = lock(&self.slot.outcome);
        match std::mem::replace(&mut *outcome, Outcome::Gone) {
            Outcome::Waiting(_) => {
                *outcome = Outcome::Waiting(Some(context.waker().clone()));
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
                    let _ = queue.send(Box::new(move |worker| discard(value, worker)));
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
            let life = filler.life.clone();
            let job: Job = Box::new(move |worker| {
                life.begin(number);
                if !filler.abandoned() {
                    worker.conn.interrupted = filler.slot.abandoned.clone();
                    let value = operation(worker);
                    worker.conn.interrupted = Arc::default();
                    // Antes do aviso: quem recebe a resposta ja encontra `is_broken` certo.
                    life.broken.store(worker.conn.is_broken(), Ordering::SeqCst);
                    if let Some(orphan) = filler.fill(value) {
                        discard(orphan, worker);
                    }
                }
                life.end();
            });
            // Thread ja encerrada: o pedido volta e e solto, o que avisa quem espera.
            let _ = queue.send(job);
        })
    }

    /// Limpeza sem resposta, na ordem da fila.
    pub(crate) fn later(&self, cleanup: impl FnOnce(&mut Worker) + Send + 'static) {
        let _ = self.queue.send(Box::new(cleanup));
    }
}

/// Abre uma conexao na thread dela. `open` recebe onde publicar o socket assim que o TCP abrir.
pub(crate) fn start(
    limit: Duration,
    open: impl FnOnce(&Life) -> Result<Connection, Error> + Send + 'static,
) -> Call<Result<Handle, Error>> {
    let life = Life::new(limit);
    Call::new(life.clone(), None, move |filler, number| {
        // Sem thread, o pedido e solto junto com a funcao, o que avisa quem espera.
        let _ = thread::Builder::new()
            .name("firebirust".into())
            .spawn(move || serve(life, number, open, filler));
    })
}

fn serve(
    life: Arc<Life>,
    number: u64,
    open: impl FnOnce(&Life) -> Result<Connection, Error>,
    filler: Filler<Result<Handle, Error>>,
) {
    let _ending = Ending(life.clone());
    life.begin(number);
    if filler.abandoned() {
        return;
    }
    let conn = match open(&life) {
        Ok(conn) => conn,
        Err(e) => {
            filler.fill(Err(e));
            return;
        }
    };
    let (queue, jobs) = mpsc::channel::<Job>();
    let mut worker = Worker { conn, statements: HashMap::new(), transactions: HashMap::new(), last_id: 0 };
    // Se ninguem mais espera a conexao, a fila fecha aqui mesmo e o laco nem comeca.
    drop(filler.fill(Ok(Handle { queue, life: life.clone() })));
    life.end();
    for job in jobs {
        job(&mut worker);
        life.broken.store(worker.conn.is_broken(), Ordering::SeqCst);
    }
}

/// O que a thread guarda. Statements e transacoes sao conhecidos do lado de fora por numeros que
/// nunca se repetem (os handles do servidor se repetem).
pub(crate) struct Worker {
    pub(crate) conn: Connection,
    statements: HashMap<u64, StatementState>,
    transactions: HashMap<u64, i32>,
    last_id: u64,
}

impl Worker {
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
        if let Some(handle) = self.transactions.get(&id)
            && self.conn.drop_transaction(*handle)
        {
            self.transactions.remove(&id);
        }
    }

    /// Solta tudo o que ficou aberto. `false` = nao deu para confirmar: a conexao nao serve mais.
    pub(crate) fn reset(&mut self) -> bool {
        for (_, statement) in self.statements.drain() {
            statement.release(&self.conn);
        }
        for (_, handle) in self.transactions.drain() {
            if !self.conn.drop_transaction(handle) {
                self.conn.mark_broken();
            }
        }
        self.conn.reset_default_for_pool();
        !self.conn.is_broken()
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
        assert!(!lock(&life.state).cut);
        life.cut(2);
        assert!(lock(&life.state).cut);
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
