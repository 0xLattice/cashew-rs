use lattice_cashew::{Header, MerkleDictionary, Transform};
use std::collections::BTreeMap;

/// A key can be any length, and each key that is the start of another puts
/// its entry one level further down. No depth is too much for a small stack.
#[test]
fn keys_nested_thousands_deep_are_stored_read_changed_and_proven() {
    const LEVELS: usize = 1200;
    let small = std::thread::Builder::new().stack_size(256 << 10);
    let work = small.spawn(|| {
        let key = |levels: usize| "k".repeat(levels);
        let root = |d: &MerkleDictionary<u32>| Header::new(d.clone()).unwrap().raw_cid;
        let inserts = (1..=LEVELS).map(|i| (key(i), Transform::Insert(i as u32)));
        let whole = MerkleDictionary::default()
            .transform(&inserts.collect())
            .unwrap();
        assert_eq!(whole.get(&key(LEVELS)).unwrap(), Some(&(LEVELS as u32)));
        assert_eq!(whole.entries().unwrap().len(), LEVELS);
        assert_eq!(whole.sorted_entries(None, LEVELS).unwrap().len(), LEVELS);

        let stored = whole.serialize_volume().unwrap().entries;
        let mut bare = whole.clone();
        for edge in &mut bare.children {
            edge.value = edge.value.removing_node();
        }
        let (read, values) = bare.resolve_keys([key(LEVELS).as_str()], &stored).unwrap();
        assert_eq!(values[&key(LEVELS)], LEVELS as u32);
        assert_eq!(read.get(&key(LEVELS)).unwrap(), Some(&(LEVELS as u32)));
        assert_eq!(
            bare.resolve_all(&stored).unwrap().entries().unwrap().len(),
            LEVELS
        );

        let ops = BTreeMap::from([
            (key(LEVELS + 1), Transform::Insert(0)),
            (key(LEVELS), Transform::Delete),
        ]);
        let (witness, after) = bare.prove_and_transform(&ops, &stored).unwrap();
        assert_eq!(root(&witness), root(&whole));
        assert_eq!(root(&after), root(&whole.transform(&ops).unwrap()));
        assert_eq!(root(&witness.transform(&ops).unwrap()), root(&after));

        let proof = whole.proof(&key(LEVELS)).unwrap();
        assert_eq!(root(&proof), root(&whole));
        assert_eq!(proof.get(&key(LEVELS)).unwrap(), Some(&(LEVELS as u32)));
    });
    work.unwrap().join().unwrap();
}
