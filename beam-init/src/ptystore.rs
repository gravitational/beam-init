use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;

use tokio::io::{AsyncReadExt, Interest};
use tokio::net::unix::pipe::Receiver;
use tokio::net::{UnixListener, UnixStream};

use beam_init::system::unix_socket::socket_send_fd;
use beam_init_api::PTY_SOCKET_PATH;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::Event;
use crate::api_impl::Credentials;

pub(crate) fn init(tx_event: mpsc::Sender<Event>, shutdown: CancellationToken) -> io::Result<()> {
    let socket = UnixListener::bind(PTY_SOCKET_PATH)?;
    let permissions = std::fs::Permissions::from_mode(0o666);
    std::fs::set_permissions(PTY_SOCKET_PATH, permissions)?;

    tokio::spawn(async move {
        loop {
            tokio::select! {
                accept = socket.accept() => {
                    match accept {
                        Ok((stream, _addr)) => {
                            tokio::spawn(handle_connection(stream, tx_event.clone()));
                        }
                        Err(err) => {
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                            eprintln!("Failed to accept fd socket connection: {err}")
                        }
                    }
                }
                _ = shutdown.cancelled() => break,
            }
        }
    });

    Ok(())
}

async fn handle_connection(mut stream: UnixStream, tx_event: mpsc::Sender<Event>) {
    let credentials = match stream.peer_cred() {
        Ok(cred) => Credentials {
            uid: cred.uid(),
            gid: cred.gid(),
        },
        Err(err) => {
            eprintln!("No Unix peer credentials: {err}");
            return;
        }
    };

    let name_len = match stream.read_u8().await {
        Ok(id) => usize::from(id),
        Err(err) => {
            eprintln!("Failed to read service name length from client: {err}");
            return;
        }
    };
    let mut name = vec![0; name_len];
    match stream.read_exact(&mut name).await {
        Ok(_) => {}
        Err(err) => {
            eprintln!("Failed to read service name from client: {err}");
            return;
        }
    };
    let name = match String::from_utf8(name) {
        Ok(name) => name,
        Err(err) => {
            eprintln!("Service name is not UTF-8: {err}");
            return;
        }
    };

    let (res_tx, res_rx) = oneshot::channel();
    tx_event
        .send(Event::GetPty {
            name,
            tx: res_tx,
            credentials,
        })
        .await
        .expect("main task crashed");

    let Ok((pty, event_pipe)) = res_rx.await else {
        // An error happened, already reported by the main task
        return;
    };

    let mut event_pipe = match Receiver::from_owned_fd(event_pipe) {
        Ok(event_pipe) => event_pipe,
        Err(err) => {
            eprintln!("Failed to make event pipe non-blocking: {err}");
            return;
        }
    };

    let res = stream
        .async_io(Interest::WRITABLE, || {
            socket_send_fd(&stream, &[0], pty.as_fd())
        })
        .await;
    if let Err(err) = res {
        eprintln!("Failed to send fd to client: {err}");
        return;
    }

    if let Err(err) = tokio::io::copy(&mut event_pipe, &mut stream).await {
        eprintln!("Failed to send events to client: {err}");
    }
}
