//! Native-endian Generic Netlink framing. Ignore unrelated attributes,
//! including any SSID, BSSID and information elements.
const CONTROL: u16 = 16;
const GET_FAMILY: u8 = 3;
const NEW_FAMILY: u8 = 1;
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(super) enum Scan {
    Started,
    Completed,
    Aborted,
}

pub fn lookup() -> [u8; 32] {
    let mut request = [0; 32];
    request[..4].copy_from_slice(&32u32.to_ne_bytes());
    request[4..6].copy_from_slice(&CONTROL.to_ne_bytes());
    request[6..8].copy_from_slice(&1u16.to_ne_bytes()); // NLM_F_REQUEST
    request[8..12].copy_from_slice(&1u32.to_ne_bytes());
    request[16] = GET_FAMILY;
    request[17] = 2;
    request[20..22].copy_from_slice(&12u16.to_ne_bytes());
    request[22..24].copy_from_slice(&2u16.to_ne_bytes()); // CTRL_ATTR_FAMILY_NAME
    request[24..].copy_from_slice(b"nl80211\0");
    request
}

fn attrs(mut data: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        let h = data.first_chunk::<4>()?;
        let n = usize::from(u16::from_ne_bytes([h[0], h[1]]));
        let ty = u16::from_ne_bytes([h[2], h[3]]) & 0x3fff;
        let bytes = data.get(4..n)?;
        data = data.get(n.next_multiple_of(4)..)?;
        Some((ty, bytes))
    })
}

fn attr(data: &[u8], kind: u16) -> Option<&[u8]> {
    attrs(data).find(|a| a.0 == kind).map(|a| a.1)
}

fn message(data: &[u8], family: u16) -> Option<(u8, &[u8])> {
    let len = u32::from_ne_bytes(*data.first_chunk()?) as usize;
    let data = data.get(..len)?;
    if data.get(4..6)? != family.to_ne_bytes() {
        return None;
    }
    Some((*data.get(16)?, data.get(20..)?))
}

pub fn scan_group(data: &[u8]) -> Option<(u16, u32)> {
    let (NEW_FAMILY, payload) = message(data, CONTROL)? else {
        return None;
    };
    let family = u16::from_ne_bytes(attr(payload, 1)?.try_into().ok()?);
    if family < CONTROL || attr(payload, 2)? != b"nl80211\0" {
        return None;
    }
    let groups = attr(payload, 7)?;
    attrs(groups).find_map(|(_, group)| {
        if attr(group, 1)? != b"scan\0" {
            return None;
        }
        let id = u32::from_ne_bytes(attr(group, 2)?.try_into().ok()?);
        (id > 0).then_some((family, id))
    })
}

// nl80211 scan multicast notifications. TRIGGER_SCAN here is an incoming
// kernel notification on the subscribed socket, never a scan request.
pub(super) fn event(data: &[u8], family: u16, index: u32) -> Option<Scan> {
    let (cmd, payload) = message(data, family)?;
    if index == 0 || attr(payload, 3)? != index.to_ne_bytes() {
        return None;
    }
    match cmd {
        33 => Some(Scan::Started),
        34 => Some(Scan::Completed),
        35 => Some(Scan::Aborted),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn field(kind: u16, value: &[u8]) -> Vec<u8> {
        let mut v = ((value.len() + 4) as u16).to_ne_bytes().to_vec();
        v.extend(kind.to_ne_bytes());
        v.extend(value);
        v.resize(v.len().next_multiple_of(4), 0);
        v
    }
    fn packet(family: u16, cmd: u8, fields: &[Vec<u8>]) -> Vec<u8> {
        let mut p = lookup()[..20].to_vec();
        p.extend(fields.concat());
        let n = p.len() as u32;
        p[..4].copy_from_slice(&n.to_ne_bytes());
        p[4..6].copy_from_slice(&family.to_ne_bytes());
        p[16] = cmd;
        p
    }
    #[test]
    fn only_kernel_scan_group_and_selected_device_events() {
        let group = [field(2, &24u32.to_ne_bytes()), field(1, b"scan\0")].concat();
        let reply = packet(
            16,
            1,
            &[
                field(1, &45u16.to_ne_bytes()),
                lookup()[20..].to_vec(),
                field(0x8007, &field(1, &group)),
            ],
        );
        assert_eq!(scan_group(&reply), Some((45, 24)));
        for i in 0..reply.len() {
            assert_eq!(scan_group(&reply[..i]), None);
        }
        for (cmd, expected) in [
            (32, None),
            (33, Some(Scan::Started)),
            (34, Some(Scan::Completed)),
            (35, Some(Scan::Aborted)),
            (36, None),
        ] {
            let p = packet(45, cmd, &[field(3, &5u32.to_ne_bytes())]);
            assert_eq!(event(&p, 45, 5), expected);
            assert_eq!(event(&p, 47, 5), None);
            assert_eq!(event(&p, 45, 4), None);
            for n in 0..p.len() {
                assert_eq!(event(&p[..n], 45, 5), None);
            }
        }
        assert_eq!(event(&packet(45, 33, &[]), 45, 5), None);
        assert_eq!(
            event(&packet(45, 33, &[field(3, &0u32.to_ne_bytes())]), 45, 0),
            None
        );
        let mut broken = reply;
        broken[20..22].fill(0);
        assert!(scan_group(&broken).is_none());
        assert!(scan_group(&lookup()).is_none());
    }
}
