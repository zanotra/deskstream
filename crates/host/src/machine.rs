//! What kind of Mac this is, for the icon clients show beside its name.

use macstream_proto::control::Machine;

/// Reads a Mac's model, either its marketing name ("MacBook Pro (16-inch, M5 Pro)") or its model
/// identifier ("MacBookPro16,1"). Apple silicon identifiers ("Mac14,3") name no family, so they
/// give None.
pub fn classify(model: &str) -> Option<Machine> {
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
            assert_eq!(classify(model), machine, "{model}");
        }
    }
}
