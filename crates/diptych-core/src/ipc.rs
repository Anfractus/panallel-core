//! Local connections: named pipes on Windows, Unix sockets elsewhere.
//!
//! Only the user who started the server can connect. On Windows the pipe's
//! access list says so and clients check who owns the pipe; on Unix the socket
//! sits in a folder only the user can enter.

use std::io;

use tokio::io::{AsyncRead, AsyncWrite};

pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

pub type BoxStream = Box<dyn Stream>;

#[cfg(windows)]
pub use windows::{Listener, connect};

#[cfg(unix)]
pub use unix::{Listener, connect};

#[cfg(windows)]
mod windows {
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::time::Duration;

    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};

    use super::BoxStream;
    use crate::platform::{PipeSecurity, pipe_server_is_current_user};

    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_PIPE_BUSY: i32 = 231;

    pub struct Listener {
        name: String,
        security: Box<PipeSecurity>,
        next: NamedPipeServer,
    }

    impl Listener {
        /// Fails with `AddrInUse` when another process already serves this name.
        pub fn bind(name: &str) -> io::Result<Self> {
            let mut security = PipeSecurity::current_user_only()?;
            let next = create(name, &mut security, true).map_err(|e| {
                if e.kind() == io::ErrorKind::PermissionDenied {
                    io::Error::new(io::ErrorKind::AddrInUse, e)
                } else {
                    e
                }
            })?;
            Ok(Self {
                name: name.to_owned(),
                security,
                next,
            })
        }

        pub async fn accept(&mut self) -> io::Result<BoxStream> {
            self.next.connect().await?;
            let fresh = create(&self.name, &mut self.security, false)?;
            Ok(Box::new(std::mem::replace(&mut self.next, fresh)))
        }
    }

    fn create(name: &str, security: &mut PipeSecurity, first: bool) -> io::Result<NamedPipeServer> {
        let mut options = ServerOptions::new();
        options
            .first_pipe_instance(first)
            .reject_remote_clients(true);
        // SAFETY: the attributes outlive the call.
        unsafe { options.create_with_security_attributes_raw(name, security.as_ptr()) }
    }

    /// Connects to a running process. `NotFound` means nobody is listening.
    pub async fn connect(name: &str) -> io::Result<BoxStream> {
        let mut tries = 0;
        let client = loop {
            match ClientOptions::new().open(name) {
                Ok(client) => break client,
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && tries < 200 => {
                    tries += 1;
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) => {
                    return Err(io::ErrorKind::NotFound.into());
                }
                Err(e) => return Err(e),
            }
        };
        if !pipe_server_is_current_user(client.as_raw_handle())? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{name} is served by another user"),
            ));
        }
        Ok(Box::new(client))
    }
}

#[cfg(unix)]
mod unix {
    use std::io;
    use std::os::unix::fs::PermissionsExt;

    use tokio::net::{UnixListener, UnixStream};

    use super::BoxStream;

    pub struct Listener {
        inner: UnixListener,
    }

    impl Listener {
        /// The caller must hold the role's lock: a socket file left behind by a
        /// process that died is removed here.
        pub fn bind(path: &str) -> io::Result<Self> {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            let inner = UnixListener::bind(path)?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
            Ok(Self { inner })
        }

        pub async fn accept(&mut self) -> io::Result<BoxStream> {
            let (stream, _) = self.inner.accept().await?;
            Ok(Box::new(stream))
        }
    }

    /// Connects to a running process. `NotFound` means nobody is listening.
    pub async fn connect(path: &str) -> io::Result<BoxStream> {
        match UnixStream::connect(path).await {
            Ok(stream) => Ok(Box::new(stream)),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                Err(io::ErrorKind::NotFound.into())
            }
            Err(e) => Err(e),
        }
    }
}

/// Whether an error from [`connect`] means nobody is listening.
pub fn is_not_running(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound
}
