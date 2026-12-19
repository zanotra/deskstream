//! What kind of computer the host is, for the icon clients show beside its name.

use deskstream_proto::control::Machine;

/// Reads a Mac's model, either its marketing name ("MacBook Pro (16-inch, M5 Pro)") or its model
/// identifier ("MacBookPro16,1"). Apple silicon identifiers ("Mac14,3") name no family, so they
/// give None.
pub fn from_mac_model(model: &str) -> Option<Machine> {
    const FAMILIES: [(&str, Machine); 7] = [
        ("MacBook", Machine::Laptop),
        ("iMac", Machine::AllInOne),
        ("Mac mini", Machine::Compact),
        ("Macmini", Machine::Compact),
        ("Mac Studio", Machine::Compact),
        ("Mac Pro", Machine::Tower),
        ("MacPro", Machine::Tower),
    ];
    let model = model.trim();
    FAMILIES
        .into_iter()
        .find(|(family, _)| model.starts_with(family))
        .map(|(_, machine)| machine)
}

/// Reads a PC's chassis type from its raw SMBIOS tables, as Windows returns them for the 'RSMB'
/// firmware table: an 8-byte header, then the structures. None when no enclosure structure names
/// a shape, as on many virtual machines and self-built PCs whose firmware says "Other".
pub fn from_smbios(raw: &[u8]) -> Option<Machine> {
    const HEADER: usize = 8;
    const ENCLOSURE: u8 = 3;
    let length = u32::from_le_bytes(raw.get(4..HEADER)?.try_into().ok()?) as usize;
    let mut tables = raw.get(HEADER..HEADER.checked_add(length)?)?;
    while let [kind, formatted, ..] = *tables {
        let formatted = usize::from(formatted);
        if formatted < 4 {
            return None;
        }
        if kind == ENCLOSURE {
            // Bit 7 of the type byte at offset 5 is the chassis lock, not part of the type.
            return tables
                .get(..formatted)?
                .get(5)
                .and_then(|chassis| from_chassis(chassis & 0x7f));
        }
        // Each structure's strings follow its formatted part and end with two NULs.
        let strings = tables.get(formatted..)?;
        let end = strings.windows(2).position(|pair| pair == [0, 0])?;
        tables = &strings[end + 2..];
    }
    None
}

/// SMBIOS chassis types, from the System Enclosure structure.
fn from_chassis(chassis: u8) -> Option<Machine> {
    match chassis {
        // Portable, Laptop, Notebook, Sub Notebook, Tablet, Convertible, Detachable.
        0x08 | 0x09 | 0x0a | 0x0e | 0x1e | 0x1f | 0x20 => Some(Machine::Laptop),
        0x0d => Some(Machine::AllInOne),
        // Pizza Box, Space-saving, Lunch Box, Embedded PC, Mini PC, Stick PC.
        0x05 | 0x0f | 0x10 | 0x22 | 0x23 | 0x24 => Some(Machine::Compact),
        // Desktop, Low Profile Desktop, Mini Tower, Tower.
        0x03 | 0x04 | 0x06 | 0x07 => Some(Machine::Tower),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marketing_names_and_model_identifiers_name_the_shape() {
        for (model, machine) in [
            ("MacBook Pro (16-inch, M5 Pro)", Some(Machine::Laptop)),
            ("MacBook Air (13-inch, M4, 2025)", Some(Machine::Laptop)),
            ("MacBookPro16,1", Some(Machine::Laptop)),
            ("MacBookAir10,1", Some(Machine::Laptop)),
            ("iMac (24-inch, 2024, Four ports)", Some(Machine::AllInOne)),
            ("iMac20,1", Some(Machine::AllInOne)),
            ("iMacPro1,1", Some(Machine::AllInOne)),
            ("Mac mini (2024)", Some(Machine::Compact)),
            ("Macmini8,1", Some(Machine::Compact)),
            ("Mac Studio (2025)", Some(Machine::Compact)),
            ("Mac Pro (2023)", Some(Machine::Tower)),
            ("MacPro7,1", Some(Machine::Tower)),
            // Apple silicon identifiers and anything unexpected.
            ("Mac16,7", None),
            ("", None),
            ("VMware7,1", None),
        ] {
            assert_eq!(from_mac_model(model), machine, "{model}");
        }
    }

    /// Raw SMBIOS as Windows returns it: the header, then the structures given.
    fn smbios(structures: &[&[u8]]) -> Vec<u8> {
        let tables = structures.concat();
        let mut raw = vec![0, 3, 4, 0];
        raw.extend_from_slice(&u32::try_from(tables.len()).unwrap().to_le_bytes());
        raw.extend_from_slice(&tables);
        raw
    }

    /// A structure of `kind` whose formatted part holds `fields` after the 4-byte header, then
    /// `strings`.
    fn structure(kind: u8, fields: &[u8], strings: &[u8]) -> Vec<u8> {
        let mut bytes = vec![kind, u8::try_from(4 + fields.len()).unwrap(), 0x00, 0x01];
        bytes.extend_from_slice(fields);
        bytes.extend_from_slice(strings);
        bytes
    }

    fn enclosure(chassis: u8) -> Vec<u8> {
        structure(3, &[1, chassis, 2, 3, 4], b"Maker\0Serial\0\0")
    }

    #[test]
    fn the_enclosure_after_other_structures_names_the_shape() {
        let bios = structure(0, &[1, 2, 0, 0], b"Vendor\0Version\0\0");
        // A structure with no strings still ends with two NULs.
        let system = structure(1, &[0, 0, 0, 0], b"\0\0");
        for (chassis, machine) in [
            (0x03, Some(Machine::Tower)),
            (0x07, Some(Machine::Tower)),
            (0x0a, Some(Machine::Laptop)),
            (0x0d, Some(Machine::AllInOne)),
            (0x23, Some(Machine::Compact)),
            // Locked chassis set bit 7.
            (0x80 | 0x09, Some(Machine::Laptop)),
            (0x01, None),
            (0x02, None),
        ] {
            let raw = smbios(&[&bios, &system, &enclosure(chassis)]);
            assert_eq!(from_smbios(&raw), machine, "chassis {chassis:#x}");
        }
    }

    #[test]
    fn truncated_or_missing_tables_name_nothing() {
        let whole = smbios(&[&structure(0, &[1], b"\0\0"), &enclosure(0x07)]);
        assert_eq!(from_smbios(&whole), Some(Machine::Tower));
        for cut in [0, 4, 8, 12, whole.len() - 3] {
            assert_eq!(from_smbios(&whole[..cut]), None, "cut at {cut}");
        }
        assert_eq!(from_smbios(&smbios(&[&structure(0, &[1], b"\0\0")])), None);
        // A formatted length shorter than the header is malformed, not a loop.
        assert_eq!(from_smbios(&smbios(&[&[0, 2, 0, 0, 0, 0]])), None);
    }
}
