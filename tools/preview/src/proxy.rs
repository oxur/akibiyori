use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::supervisor::Result;

const SOCKET_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_CONNECTIONS: usize = 64;

pub(crate) struct Backend {
    address: SocketAddr,
    ready_path: String,
    retired: AtomicBool,
    next_socket: AtomicU64,
    sockets: Mutex<Vec<(u64, TcpStream)>>,
}

impl Backend {
    pub(crate) fn new(address: SocketAddr, ready_path: String) -> Arc<Self> {
        Arc::new(Self {
            address,
            ready_path,
            retired: AtomicBool::new(false),
            next_socket: AtomicU64::new(0),
            sockets: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn ready_path(&self) -> &str {
        &self.ready_path
    }

    pub(crate) fn address(&self) -> SocketAddr {
        self.address
    }

    fn register(&self, stream: &TcpStream) -> std::io::Result<u64> {
        stream.set_read_timeout(Some(SOCKET_TIMEOUT))?;
        stream.set_write_timeout(Some(SOCKET_TIMEOUT))?;
        let clone = stream.try_clone()?;
        let mut sockets = self
            .sockets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.retired.load(Ordering::Acquire) {
            let _ = stream.shutdown(Shutdown::Both);
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "backend retired",
            ));
        }
        let id = self.next_socket.fetch_add(1, Ordering::Relaxed);
        sockets.push((id, clone));
        Ok(id)
    }

    fn unregister(&self, ids: &[u64]) {
        self.sockets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(id, _)| !ids.contains(id));
    }

    pub(crate) fn retire(&self) {
        self.retired.store(true, Ordering::Release);
        let sockets = self
            .sockets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (_, socket) in sockets.iter() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

pub(crate) struct Proxy {
    listener: TcpListener,
    active: Arc<RwLock<Option<Arc<Backend>>>>,
    stop: Arc<AtomicBool>,
    connections: Arc<AtomicUsize>,
    accept_thread: Option<JoinHandle<()>>,
}

impl Proxy {
    pub(crate) fn bind(address: SocketAddr) -> Result<Self> {
        let listener = TcpListener::bind(address)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            active: Arc::new(RwLock::new(None)),
            stop: Arc::new(AtomicBool::new(false)),
            connections: Arc::new(AtomicUsize::new(0)),
            accept_thread: None,
        })
    }

    pub(crate) fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.listener.local_addr()?)
    }

    pub(crate) fn start(&mut self) -> Result<()> {
        let listener = self.listener.try_clone()?;
        let active = Arc::clone(&self.active);
        let stop = Arc::clone(&self.stop);
        let connections = Arc::clone(&self.connections);
        self.accept_thread = Some(
            thread::Builder::new()
                .name("akibiyori-preview-accept".to_owned())
                .spawn(move || {
                    let mut workers = Vec::<JoinHandle<()>>::new();
                    while !stop.load(Ordering::Acquire) {
                        let (finished, live): (Vec<_>, Vec<_>) =
                            workers.drain(..).partition(JoinHandle::is_finished);
                        workers = live;
                        for finished in finished {
                            let _ = finished.join();
                        }
                        match listener.accept() {
                            Ok((front, _)) => {
                                if !reserve_connection(&connections) {
                                    let _ = front.shutdown(Shutdown::Both);
                                    continue;
                                }
                                let backend = active
                                    .read()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .clone();
                                if let Some(backend) = backend {
                                    let connection_count = Arc::clone(&connections);
                                    let spawn = thread::Builder::new()
                                        .name("akibiyori-preview-connection".to_owned())
                                        .spawn(move || {
                                            let _permit = ConnectionPermit(connection_count);
                                            bridge(front, backend);
                                        });
                                    match spawn {
                                        Ok(handle) => workers.push(handle),
                                        Err(_) => {
                                            connections.fetch_sub(1, Ordering::AcqRel);
                                        }
                                    }
                                } else {
                                    connections.fetch_sub(1, Ordering::AcqRel);
                                    let _ = front.shutdown(Shutdown::Both);
                                }
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(25))
                            }
                            Err(_) => break,
                        }
                    }
                    for worker in workers {
                        let _ = worker.join();
                    }
                })?,
        );
        Ok(())
    }

    pub(crate) fn publish(&self, backend: Arc<Backend>) {
        let old = self
            .active
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(backend);
        if let Some(old) = old {
            old.retire();
        }
    }

    pub(crate) fn clear(&self) {
        let old = self
            .active
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(old) = old {
            old.retire();
        }
    }

    pub(crate) fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.clear();
        if let Some(thread) = self.accept_thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn bridge(mut front: TcpStream, backend: Arc<Backend>) {
    if backend.retired.load(Ordering::Acquire) {
        let _ = front.shutdown(Shutdown::Both);
        return;
    }
    let Ok(mut back) = TcpStream::connect_timeout(&backend.address, SOCKET_TIMEOUT) else {
        let _ = front.shutdown(Shutdown::Both);
        return;
    };
    let Ok(mut front_read) = front.try_clone() else {
        let _ = front.shutdown(Shutdown::Both);
        let _ = back.shutdown(Shutdown::Both);
        return;
    };
    let Ok(mut back_write) = back.try_clone() else {
        let _ = front.shutdown(Shutdown::Both);
        let _ = back.shutdown(Shutdown::Both);
        return;
    };
    let Ok(front_id) = backend.register(&front) else {
        let _ = front.shutdown(Shutdown::Both);
        let _ = back.shutdown(Shutdown::Both);
        return;
    };
    let Ok(back_id) = backend.register(&back) else {
        backend.unregister(&[front_id]);
        let _ = front.shutdown(Shutdown::Both);
        let _ = back.shutdown(Shutdown::Both);
        return;
    };
    let worker_backend = Arc::clone(&backend);
    let outgoing = match thread::Builder::new()
        .name("akibiyori-preview-relay".to_owned())
        .spawn(move || copy_with_offset(&mut front_read, &mut back_write, worker_backend))
    {
        Ok(outgoing) => outgoing,
        Err(_) => {
            let _ = front.shutdown(Shutdown::Both);
            let _ = back.shutdown(Shutdown::Both);
            backend.unregister(&[front_id, back_id]);
            return;
        }
    };
    let backend_eof = copy_with_offset(&mut back, &mut front, Arc::clone(&backend));
    if backend_eof {
        let _ = front.shutdown(Shutdown::Both);
        let _ = back.shutdown(Shutdown::Both);
    }
    let _ = outgoing.join();
    let _ = front.shutdown(Shutdown::Both);
    let _ = back.shutdown(Shutdown::Both);
    backend.unregister(&[front_id, back_id]);
}

fn copy_with_offset(reader: &mut TcpStream, writer: &mut TcpStream, backend: Arc<Backend>) -> bool {
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => {
                let _ = writer.shutdown(Shutdown::Write);
                return true;
            }
            Ok(count) => {
                let mut offset = 0;
                while offset < count {
                    match writer.write(&buffer[offset..count]) {
                        Ok(0) => {
                            let _ = reader.shutdown(Shutdown::Both);
                            let _ = writer.shutdown(Shutdown::Both);
                            return false;
                        }
                        Ok(written) => offset += written,
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock
                                || error.kind() == std::io::ErrorKind::TimedOut =>
                        {
                            if backend.retired.load(Ordering::Acquire) {
                                return false;
                            }
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => {
                            let _ = reader.shutdown(Shutdown::Both);
                            let _ = writer.shutdown(Shutdown::Both);
                            return false;
                        }
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::TimedOut =>
            {
                if backend.retired.load(Ordering::Acquire) {
                    return false;
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = reader.shutdown(Shutdown::Both);
                let _ = writer.shutdown(Shutdown::Both);
                return false;
            }
        }
    }
}

fn reserve_connection(counter: &AtomicUsize) -> bool {
    let mut current = counter.load(Ordering::Acquire);
    loop {
        if current >= MAX_CONNECTIONS {
            return false;
        }
        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}

struct ConnectionPermit(Arc<AtomicUsize>);

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}
