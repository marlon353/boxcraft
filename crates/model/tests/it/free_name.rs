use boxcraft_model::{Definition, Library, Machine, MachineId};
use proptest::collection::vec;
use proptest::prelude::{Strategy, any, prop_assert, proptest};
use std::collections::HashSet;

const NAME: &str = "[a-zA-Z0-9é漢._-]([a-zA-Z0-9é漢 ._-]{0,78}[a-zA-Z0-9é漢._-])?";

fn machine(index: usize, name: String) -> Machine {
    Machine {
        id: MachineId::from_u128(index as u128 + 1),
        config: Definition { name, ..Definition::default() },
        disk: None,
        forwards: vec![],
        shares: vec![],
        data_disks: vec![],
        created: None,
    }
}

/// `wanted` with a number after it, shortened the way a valid name must be.
fn numbered(wanted: &str, n: usize) -> String {
    let suffix = format!(" {n}");
    let base: String = wanted.chars().take(80 - suffix.chars().count()).collect();
    format!("{}{suffix}", base.trim_end())
}

/// A valid library that already holds `wanted` and some of its numbered names, often every one
/// from 2 up, in any letter case, together with other valid names; and `wanted` as a person may
/// type it, with spaces around it.
fn case() -> impl Strategy<Value = (Library, String)> {
    (NAME, 0_usize..12, any::<bool>(), vec((any::<bool>(), any::<bool>()), 12), vec(NAME, 0..6), 0_usize..3).prop_map(
        |(wanted, count, all, taken, others, padding)| {
            let mut names = vec![wanted.clone()];
            for (n, (keep, upper)) in (2..count + 2).zip(taken) {
                if all || keep {
                    let name = numbered(&wanted, n);
                    names.push(if upper { name.to_ascii_uppercase() } else { name });
                }
            }
            names.extend(others);
            let mut seen = HashSet::new();
            names.retain(|name| seen.insert(name.to_lowercase()));
            let machines = names.into_iter().enumerate().map(|(i, name)| machine(i, name)).collect();
            let pad = " ".repeat(padding);
            (Library { machines, ..Default::default() }, format!("{pad}{wanted}{pad}"))
        },
    )
}

proptest! {
    #![proptest_config(craft_testkit::prop::config(256))]

    #[test]
    fn a_free_name_keeps_a_valid_library_valid((library, wanted) in case()) {
        prop_assert!(library.validate().is_ok());
        let mut library = library;
        let free = library.free_name(&wanted);
        let index = library.machines.len();
        library.machines.push(machine(index, free.clone()));
        prop_assert!(library.validate().is_ok(), "{free:?} for {wanted:?}");
    }
}
