//! A tiny SOCKS5 proxy that forwards every connection through the Tor client. It lets the in-app
//! media browser (WebKitGTK, driven by wry's `ProxyConfig::Socks5`) reach both the clearnet AND
//! `.onion` sites over Tor, with no separate Tor daemon or SOCKS port exposed by arti.
//!
//! It binds on `127.0.0.1` only, speaks no-auth SOCKS5 CONNECT (RFC 1928), and hands the requested
//! host/port straight to `TorClient::connect` with onion services enabled — so WebKit's remote-DNS
//! SOCKS5 (it sends the hostname, not a resolved IP) means onion addresses arrive here intact.
use crate::Client;
use arti_client::config::BoolOrAuto;
use arti_client::StreamPrefs;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::compat::FuturesAsyncReadCompatExt;

/// Start the bridge on `127.0.0.1:0` and return the port it bound. The accept loop runs for the life
/// of the process (one spawned task per browser connection).
pub async fn start(client: Arc<Client>) -> io::Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let client = client.clone();
            tokio::spawn(async move {
                if let Err(e) = handle(sock, client).await {
                    tracing::debug!("socks bridge connection ended: {e}");
                }
            });
        }
    });
    Ok(port)
}

async fn handle(mut sock: TcpStream, client: Arc<Client>) -> io::Result<()> {
    // Greeting: VER, NMETHODS, methods...
    let mut head = [0u8; 2];
    sock.read_exact(&mut head).await?;
    if head[0] != 0x05 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not SOCKS5"));
    }
    let mut methods = vec![0u8; head[1] as usize];
    sock.read_exact(&mut methods).await?;
    sock.write_all(&[0x05, 0x00]).await?; // choose "no authentication"

    // Request: VER, CMD, RSV, ATYP, ADDR, PORT.
    let mut req = [0u8; 4];
    sock.read_exact(&mut req).await?;
    if req[0] != 0x05 || req[1] != 0x01 {
        // Only CONNECT is supported (no BIND / UDP ASSOCIATE).
        reply(&mut sock, 0x07).await?; // command not supported
        return Ok(());
    }
    let host = match req[3] {
        0x01 => {
            let mut a = [0u8; 4];
            sock.read_exact(&mut a).await?;
            Ipv4Addr::from(a).to_string()
        }
        0x04 => {
            let mut a = [0u8; 16];
            sock.read_exact(&mut a).await?;
            Ipv6Addr::from(a).to_string()
        }
        0x03 => {
            let mut len = [0u8; 1];
            sock.read_exact(&mut len).await?;
            let mut d = vec![0u8; len[0] as usize];
            sock.read_exact(&mut d).await?;
            String::from_utf8_lossy(&d).into_owned()
        }
        _ => {
            reply(&mut sock, 0x08).await?; // address type not supported
            return Ok(());
        }
    };
    let mut pbuf = [0u8; 2];
    sock.read_exact(&mut pbuf).await?;
    let port = u16::from_be_bytes(pbuf);

    let mut prefs = StreamPrefs::new();
    prefs.connect_to_onion_services(BoolOrAuto::Explicit(true));
    match client.connect_with_prefs((host.as_str(), port), &prefs).await {
        Ok(stream) => {
            reply(&mut sock, 0x00).await?; // succeeded
            let mut tor = stream.compat(); // futures AsyncRead/Write -> tokio AsyncRead/Write
            let _ = tokio::io::copy_bidirectional(&mut sock, &mut tor).await;
            Ok(())
        }
        Err(_) => {
            reply(&mut sock, 0x05).await?; // connection refused
            Ok(())
        }
    }
}

/// Send a SOCKS5 reply with the given status and a dummy bound address (BND.ADDR 0.0.0.0:0).
async fn reply(sock: &mut TcpStream, status: u8) -> io::Result<()> {
    sock.write_all(&[0x05, status, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await
}
