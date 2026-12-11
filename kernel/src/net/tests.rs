use super::*;
use crate::{check, check_eq};

fn checksums() {
    // RFC 1071's example words.
    check_eq!(checksum(&[&[0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7]]), !0xddf2);
    // A real IPv4 header checksums to zero once filled in.
    let h = [
        0x45, 0x00, 0x00, 0x73, 0x00, 0x00, 0x40, 0x00, 0x40, 0x11, 0xb8, 0x61, 0xc0, 0xa8, 0x00,
        0x01, 0xc0, 0xa8, 0x00, 0xc7,
    ];
    check_eq!(checksum(&[&h]), 0);
    // Odd lengths pad with a zero byte; split chunks equal one chunk.
    check_eq!(checksum(&[&[1, 2, 3]]), checksum(&[&[1, 2, 3, 0]]));
    check_eq!(checksum(&[&[1, 2], &[3, 4, 5]]), checksum(&[&[1, 2, 3, 4, 5]]));
}
crate::ktest!("net", checksums);

fn addresses() {
    check_eq!(Ip::parse("10.0.2.15"), Some(Ip([10, 0, 2, 15])));
    check_eq!(Ip::parse("255.255.255.255"), Some(Ip::BROADCAST));
    for bad in ["", "1.2.3", "1.2.3.4.5", "256.1.1.1", "a.b.c.d", "1..2.3", "example.com"] {
        check!(Ip::parse(bad).is_none(), "{bad}");
    }
    check_eq!(alloc::format!("{}", Ip([192, 168, 0, 1])), "192.168.0.1");
    check_eq!(alloc::format!("{}", Mac([0x52, 0x54, 0, 0x12, 0x34, 0x56])), "52:54:00:12:34:56");
}
crate::ktest!("net", addresses);

fn dhcp_reply_parsing() {
    let xid: u32 = 0x1234_5678;
    let mut m = alloc::vec![0u8; 240];
    m[0] = 2;
    m[4..8].copy_from_slice(&xid.to_be_bytes());
    m[16..20].copy_from_slice(&[10, 0, 2, 15]);
    m[236..240].copy_from_slice(&[99, 130, 83, 99]);
    m.extend_from_slice(&[53, 1, 2, 0, 54, 4, 10, 0, 2, 2, 1, 4, 255, 255, 255, 0]);
    m.extend_from_slice(&[3, 4, 10, 0, 2, 2, 6, 8, 10, 0, 2, 3, 8, 8, 8, 8, 255]);
    let r = dhcp::parse(&m, xid);
    check_eq!(
        r,
        Some(dhcp::Reply {
            kind: 2,
            yiaddr: Ip([10, 0, 2, 15]),
            server: Ip([10, 0, 2, 2]),
            netmask: Ip([255, 255, 255, 0]),
            router: Ip([10, 0, 2, 2]),
            dns: Ip([10, 0, 2, 3]),
        })
    );
    check!(dhcp::parse(&m, xid + 1).is_none(), "other transaction");
    // Truncated options are rejected, not read past the end.
    let cut = &m[..m.len() - 6];
    check!(dhcp::parse(cut, xid).is_none());
}
crate::ktest!("net", dhcp_reply_parsing);

fn dns_messages() {
    let q = dns::query(7, "www.example.com").unwrap();
    check!(&q[12..] == b"\x03www\x07example\x03com\x00\x00\x01\x00\x01");
    check!(dns::query(1, "a..b").is_err());
    check!(dns::query(1, "").is_err());
    // Response: the question, a CNAME (compressed name), then an A record.
    let mut r = q.clone();
    r[2] = 0x81;
    r[3] = 0x80;
    r[7] = 2; // two answers
    r.extend_from_slice(&[0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 60, 0, 2, 0xc0, 16]);
    r.extend_from_slice(&[0xc0, 16, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 93, 184, 216, 34]);
    check_eq!(dns::parse(&r, &q), Some(Some(Ip([93, 184, 216, 34]))));
    // A reply to another ID, or for another name, is not ours.
    check_eq!(dns::parse(&r, &dns::query(8, "www.example.com").unwrap()), None);
    check_eq!(dns::parse(&r, &dns::query(7, "www.example.org").unwrap()), None);
    // No answers: a valid "not found".
    let mut nx = q.clone();
    nx[2] = 0x81;
    nx[3] = 0x83;
    check_eq!(dns::parse(&nx, &q), Some(None));
    // A truncated record is rejected.
    check_eq!(dns::parse(&r[..r.len() - 2], &q), None);
    // Literal addresses resolve without a server.
    check_eq!(dns::resolve("10.0.2.100"), Ok(Ip([10, 0, 2, 100])));
}
crate::ktest!("net", dns_messages);

fn tcp_segments() {
    check!(tcp::seq_ge(5, 5) && tcp::seq_ge(6, 5) && !tcp::seq_ge(4, 5));
    check!(tcp::seq_ge(3, u32::MAX - 2), "wraps");
    let (a, b) = (Ip([10, 0, 2, 15]), Ip([10, 0, 2, 2]));
    let seg = |seq, ack, flags| tcp::Segment {
        src: a,
        dst: b,
        sport: 49152,
        dport: 80,
        seq,
        ack,
        flags,
        window: 4096,
    };
    let s = seg(1000, 0, 0x02).build(&[]);
    check_eq!(s.len(), 24, "SYN carries the MSS option");
    check_eq!(pseudo_checksum(a, b, ipv4::PROTO_TCP, &s), 0);
    let s = seg(1001, 77, 0x18).build(b"GET / HTTP/1.0\r\n\r\n");
    check_eq!(s[12] >> 4, 5);
    check_eq!(pseudo_checksum(a, b, ipv4::PROTO_TCP, &s), 0);
}
crate::ktest!("net", tcp_segments);

/// With a NIC (QEMU user networking): the gateway answers pings, and the
/// test HTTP server behind 10.0.2.100 answers a request.
fn live_network() {
    if nic().is_none() || config().ip.is_unspecified() {
        log::info!("ktest: net: no configured NIC, live checks skipped");
        return;
    }
    let c = config();
    check_eq!(c.ip, Ip([10, 0, 2, 15]));
    check_eq!(c.gateway, Ip([10, 0, 2, 2]));
    check_eq!(icmp::ping(c.gateway, 2000), Ok(true));
    let conn = match tcp::connect(Ip([10, 0, 2, 100]), 80) {
        Ok(c) => c,
        Err(e) => {
            check!(false, "connect: {e:?}");
            return;
        }
    };
    let req = b"GET /ktest HTTP/1.0\r\n\r\n";
    check_eq!(conn.send(req), Ok(req.len()));
    let mut got = alloc::vec::Vec::new();
    let mut buf = [0u8; 700];
    loop {
        match conn.recv(&mut buf, 5000) {
            Ok(0) => break,
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(e) => {
                check!(false, "recv: {e:?}");
                break;
            }
        }
    }
    conn.close();
    let text = core::str::from_utf8(&got).unwrap_or("");
    check!(text.starts_with("HTTP/1.0 200 OK"), "{text}");
    check!(text.contains("aether-net-ok /ktest"), "{text}");
}
crate::ktest!("net", live_network);

/// A 100 KB response through the 32 KiB receive window, read slowly so the
/// window closes and has to be reopened.
fn live_bulk_transfer() {
    if nic().is_none() || config().ip.is_unspecified() {
        return;
    }
    let conn = match tcp::connect(Ip([10, 0, 2, 100]), 80) {
        Ok(c) => c,
        Err(e) => {
            check!(false, "connect: {e:?}");
            return;
        }
    };
    let req = b"GET /big HTTP/1.0\r\n\r\n";
    check_eq!(conn.send(req), Ok(req.len()));
    let mut total = 0;
    let mut buf = [0u8; 512];
    let mut reads = 0;
    loop {
        match conn.recv(&mut buf, 5000) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) => {
                check!(false, "recv after {total} bytes: {e:?}");
                break;
            }
        }
        reads += 1;
        if reads % 16 == 0 {
            let _ = crate::sched::sleep_ms(1);
        }
    }
    conn.close();
    let header = "HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\n\r\n".len();
    check_eq!(total, header + 6000 * 17);
}
crate::ktest!("net", live_bulk_transfer);
