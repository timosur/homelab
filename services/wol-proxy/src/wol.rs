//! Wake-on-LAN primitives: magic packet construction and delivery.

use std::net::{Ipv4Addr, SocketAddrV4};

use tokio::net::UdpSocket;

/// Build the WoL magic packet: 6×0xFF followed by the target MAC repeated 16
/// times (102 bytes total).
pub fn magic_packet(mac: &[u8; 6]) -> [u8; 102] {
    let mut packet = [0xFFu8; 102];
    for index in 0..16 {
        let start = 6 + index * 6;
        packet[start..start + 6].copy_from_slice(mac);
    }
    packet
}

/// Send a magic packet as a UDP datagram to `<broadcast>:9` (or `port`).
///
/// The socket enables SO_BROADCAST so directed broadcast addresses work; the
/// kernel picks the outgoing interface from the route to the broadcast
/// address.
pub async fn send_magic_packet(
    mac: &[u8; 6],
    broadcast: Ipv4Addr,
    port: u16,
) -> Result<(), std::io::Error> {
    let socket = UdpSocket::bind("0.0.0.0:0").await?;
    socket.set_broadcast(true)?;
    let target = SocketAddrV4::new(broadcast, port);
    let packet = magic_packet(mac);
    let sent = socket.send_to(&packet, target).await?;
    if sent != packet.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::WriteZero,
            "magic packet was truncated",
        ));
    }
    Ok(())
}

/// The broadcast address to use for a node, falling back to the configured
/// default or the limited broadcast address.
pub fn broadcast_for(node_broadcast: Option<&str>, default_broadcast: Option<&str>) -> Ipv4Addr {
    node_broadcast
        .and_then(|value| value.parse().ok())
        .or_else(|| default_broadcast.and_then(|value| value.parse().ok()))
        .unwrap_or(Ipv4Addr::new(255, 255, 255, 255))
}

#[cfg(test)]
mod tests {
    // Ports the magic-packet behavior the Python service delegated to the
    // wakeonlan(1) binary (wol_proxy/wol.py shelled out to `wakeonlan`); the
    // Python suite had no direct packet test, so these assert the wire format
    // itself.
    use super::*;

    #[test]
    fn magic_packet_is_six_ff_bytes_then_sixteen_mac_copies() {
        // A locally-administered test MAC, never a real device address.
        let mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x03];
        let packet = magic_packet(&mac);
        assert_eq!(packet.len(), 102);
        assert_eq!(&packet[..6], &[0xFF; 6]);
        for copy in 0..16 {
            let start = 6 + copy * 6;
            assert_eq!(&packet[start..start + 6], &mac, "copy {copy}");
        }
    }

    #[tokio::test]
    async fn magic_packet_arrives_as_a_single_udp_datagram() {
        let receiver = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = receiver.local_addr().unwrap().port();
        let mac = [0x02, 0, 0, 0, 0, 1];
        send_magic_packet(&mac, Ipv4Addr::LOCALHOST, port)
            .await
            .unwrap();
        let mut buffer = [0u8; 200];
        let (received, _) = receiver.recv_from(&mut buffer).await.unwrap();
        assert_eq!(&buffer[..received], &magic_packet(&mac));
    }

    #[test]
    fn broadcast_selection_prefers_node_then_default_then_limited() {
        assert_eq!(
            broadcast_for(Some("192.0.2.255"), Some("198.51.100.255")),
            "192.0.2.255".parse::<Ipv4Addr>().unwrap()
        );
        assert_eq!(
            broadcast_for(None, Some("198.51.100.255")),
            "198.51.100.255".parse::<Ipv4Addr>().unwrap()
        );
        assert_eq!(broadcast_for(None, None), Ipv4Addr::new(255, 255, 255, 255));
    }
}
