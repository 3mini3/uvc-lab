use std::{
    ffi::c_void,
    fs::OpenOptions,
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, RawHandle},
    },
    ptr,
};

#[repr(C)]
struct Guid(u32, u16, u16, [u8; 8]);
#[repr(C)]
struct Key(Guid, u32);
const INSTANCE: Key = Key(
    Guid(
        0x78c34fc8,
        0x104a,
        0x4aca,
        [0x9e, 0xa4, 0x52, 0x4d, 0x52, 0x99, 0x6e, 0x57],
    ),
    256,
);
const HUB: Guid = Guid(
    0xf18a0e88,
    0xc30c,
    0x11d0,
    [0x88, 0x15, 0, 0xa0, 0xc9, 0x6, 0xbe, 0xd8],
);

#[link(name = "Cfgmgr32")]
unsafe extern "system" {
    fn CM_Get_Device_Interface_PropertyW(
        path: *const u16,
        key: *const Key,
        kind: *mut u32,
        buf: *mut u8,
        bytes: *mut u32,
        flags: u32,
    ) -> u32;
    fn CM_Locate_DevNodeW(node: *mut u32, id: *const u16, flags: u32) -> u32;
    fn CM_Get_Parent(parent: *mut u32, node: u32, flags: u32) -> u32;
    fn CM_Get_Device_IDW(node: u32, id: *mut u16, cap: u32, flags: u32) -> u32;
    fn CM_Get_Device_Interface_List_SizeW(
        cap: *mut u32,
        guid: *const Guid,
        id: *const u16,
        flags: u32,
    ) -> u32;
    fn CM_Get_Device_Interface_ListW(
        guid: *const Guid,
        id: *const u16,
        paths: *mut u16,
        cap: u32,
        flags: u32,
    ) -> u32;
    fn CM_Get_DevNode_Registry_PropertyW(
        node: u32,
        prop: u32,
        kind: *mut u32,
        buf: *mut c_void,
        bytes: *mut u32,
        flags: u32,
    ) -> u32;
}
#[link(name = "Kernel32")]
unsafe extern "system" {
    fn DeviceIoControl(
        h: RawHandle,
        code: u32,
        src: *mut c_void,
        n: u32,
        dst: *mut c_void,
        max: u32,
        out: *mut u32,
        ov: *mut c_void,
    ) -> i32;
}

fn str_z(w: &[u16]) -> String {
    String::from_utf16_lossy(w.split(|c| *c == 0).next().unwrap_or_default())
}
fn read_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn speed(ex: u8, v2: Option<u32>) -> Option<&'static str> {
    if let Some(bits) = v2 {
        if bits & 4 != 0 {
            return Some("SuperSpeedPlus (USB 3.x)");
        }
        if bits & 1 != 0 {
            return Some("SuperSpeed (USB 3.x)");
        }
    }
    match ex {
        0 => Some("Low-Speed (1.5 Mb/s)"),
        1 => Some("Full-Speed (12 Mb/s)"),
        2 => Some("High-Speed (USB 2.0, 480 Mb/s)"),
        3 => Some("SuperSpeed (USB 3.x)"),
        _ => None,
    }
}

fn ioctl(h: RawHandle, function: u32, b: &mut [u8]) -> Option<usize> {
    let mut n = 0;
    let p = b.as_mut_ptr().cast();
    // FILE_DEVICE_USB=0x22; METHOD_BUFFERED; FILE_ANY_ACCESS
    let res = unsafe {
        DeviceIoControl(
            h,
            (0x22 << 16) | (function << 2),
            p,
            b.len() as u32,
            p,
            b.len() as u32,
            &mut n,
            ptr::null_mut(),
        )
    };
    (res != 0 && n as usize <= b.len()).then_some(n as usize)
}

fn instance(node: u32) -> Option<Vec<u16>> {
    let mut id = vec![0; 512];
    (unsafe { CM_Get_Device_IDW(node, id.as_mut_ptr(), id.len() as u32, 0) } == 0).then_some(id)
}

fn hub_path(id: &[u16]) -> Option<String> {
    let mut cap = 0;
    if unsafe { CM_Get_Device_Interface_List_SizeW(&mut cap, &HUB, id.as_ptr(), 0) } != 0
        || !(3..65536).contains(&cap)
    {
        return None;
    }
    let mut b = vec![0; cap as usize];
    if unsafe { CM_Get_Device_Interface_ListW(&HUB, id.as_ptr(), b.as_mut_ptr(), cap, 0) } != 0 {
        return None;
    }
    let mut paths = b.split(|x| *x == 0).filter(|w| !w.is_empty());
    let only = String::from_utf16(paths.next()?).ok()?;
    if paths.next().is_some() {
        return None;
    }
    Some(only)
}

fn link(path: &str) -> Option<&'static str> {
    let path = path.strip_prefix("@device:pnp:").unwrap_or(path);
    let w: Vec<_> = path.encode_utf16().chain([0]).collect();
    let mut id = vec![0u16; 512];
    let (mut kind, mut bytes) = (0, id.len() as u32 * 2);
    if unsafe {
        CM_Get_Device_Interface_PropertyW(
            w.as_ptr(),
            &INSTANCE,
            &mut kind,
            id.as_mut_ptr().cast(),
            &mut bytes,
            0,
        )
    } != 0
        || kind != 0x12
    {
        return None;
    }
    if !str_z(&id).to_ascii_uppercase().starts_with("USB\\VID_") {
        return None;
    }
    let mut node = 0;
    if unsafe { CM_Locate_DevNodeW(&mut node, id.as_ptr(), 0) } != 0 {
        return None;
    }
    for _ in 0..8 {
        let mut parent = 0;
        if unsafe { CM_Get_Parent(&mut parent, node, 0) } != 0 {
            return None;
        }
        let parent_id = instance(parent)?;
        if let Some(hub) = hub_path(&parent_id) {
            // The USB device node directly below the hub (NOT its composite MI function).
            let mut port = 0u32;
            let (mut typ, mut len) = (0, 4);
            if unsafe {
                CM_Get_DevNode_Registry_PropertyW(
                    node,
                    0x1d,
                    &mut typ,
                    (&mut port as *mut u32).cast(),
                    &mut len,
                    0,
                )
            } != 0
                || typ != 4
                || len != 4
                || !(1..=255).contains(&port)
            {
                return None;
            }
            let mut driver = [0u16; 512];
            let (mut typ, mut len) = (0, driver.len() as u32 * 2);
            if unsafe {
                CM_Get_DevNode_Registry_PropertyW(
                    node,
                    0xa,
                    &mut typ,
                    driver.as_mut_ptr().cast(),
                    &mut len,
                    0,
                )
            } != 0
                || typ != 1
            {
                return None;
            }
            let key = str_z(&driver);
            if key.is_empty() {
                return None;
            }
            let file = OpenOptions::new()
                .access_mode(0)
                .share_mode(3)
                .open(hub)
                .ok()?;
            let h = file.as_raw_handle();
            let mut d = [0; 2048];
            d[..4].copy_from_slice(&port.to_le_bytes());
            let n = ioctl(h, 264, &mut d)?;
            if n < 10 || read_u32(&d, 4) as usize > n {
                return None;
            }
            let key_at_port: Vec<_> = d[8..n]
                .chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .collect();
            if !key.eq_ignore_ascii_case(&str_z(&key_at_port)) {
                return None;
            }
            let mut ex = [0; 2048];
            ex[..4].copy_from_slice(&port.to_le_bytes());
            if ioctl(h, 274, &mut ex)? < 35 || read_u32(&ex, 31) != 1 || ex[24] != 0 {
                return None;
            }
            let mut v2 = [0; 16];
            v2[..4].copy_from_slice(&port.to_le_bytes());
            v2[4..8].copy_from_slice(&16u32.to_le_bytes());
            v2[8..12].copy_from_slice(&4u32.to_le_bytes()); // request USB 3.x protocol data
            let flags = ioctl(h, 279, &mut v2)
                .filter(|n| *n >= 16)
                .map(|_| read_u32(&v2, 12));
            return speed(ex[23], flags);
        }
        if !str_z(&parent_id)
            .to_ascii_uppercase()
            .starts_with("USB\\VID_")
        {
            return None;
        }
        node = parent;
    }
    None
}

pub fn probe(device_path: &str) -> String {
    link(device_path).unwrap_or("Unknown / Non-USB").into()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn current_not_capability() {
        assert_eq!(
            speed(2, Some(0b1010)),
            Some("High-Speed (USB 2.0, 480 Mb/s)")
        );
        assert_eq!(speed(2, Some(1)), Some("SuperSpeed (USB 3.x)"));
        assert_eq!(speed(2, Some(5)), Some("SuperSpeedPlus (USB 3.x)"));
        assert_eq!(speed(255, None), None);
        assert_eq!(probe("invalid camera"), "Unknown / Non-USB");
    }
}
