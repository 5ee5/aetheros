//! A socket descriptor: an unconnected slot that `connect` fills with a
//! TCP connection (the only kind the ABI offers). Closing the last
//! descriptor closes the connection.

use alloc::sync::Arc;

use super::Ip;
use super::tcp::{self, Conn, TcpError};
use crate::sync::IrqSpinLock;

/// How long a read waits for the peer before giving up (as the reference).
pub const RECV_TIMEOUT_MS: u64 = 30_000;

pub struct Socket {
    conn: IrqSpinLock<Option<Arc<Conn>>>,
}

impl Socket {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { conn: IrqSpinLock::new(None) })
    }

    fn conn(&self) -> Option<Arc<Conn>> {
        self.conn.lock().clone()
    }

    pub fn connect(&self, ip: Ip, port: u16) -> Result<(), TcpError> {
        if self.conn().is_some() {
            return Err(TcpError::NotConnected);
        }
        let c = tcp::connect(ip, port)?;
        let old = self.conn.lock().replace(c);
        if let Some(old) = old {
            old.close();
        }
        Ok(())
    }

    pub fn send(&self, data: &[u8]) -> Result<usize, TcpError> {
        self.conn().ok_or(TcpError::NotConnected)?.send(data)
    }

    /// `Ok(0)` at end of stream (or when never connected).
    pub fn recv(&self, out: &mut [u8]) -> Result<usize, TcpError> {
        match self.conn() {
            Some(c) => c.recv(out, RECV_TIMEOUT_MS),
            None => Ok(0),
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        if let Some(c) = self.conn.lock().take() {
            c.close();
        }
    }
}
