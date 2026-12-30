//! Immutable compressed radix dictionaries. Child commitments preserve sparse subtrees.
use crate::{ContentSource, Error, Header, SerializedVolume};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc};
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry<T> {
    pub key: String,
    pub value: T,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound(serialize = "V:Serialize", deserialize = "V:Deserialize<'de>"))]
pub struct RadixNode<V> {
    pub prefix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<V>,
    #[serde(with = "children_wire")]
    pub children: Vec<Entry<Header<RadixNode<V>>>>,
}
/// Lets go of the nodes below one at a time, so that a deep tree is freed in
/// no more stack than a shallow one.
impl<V> Drop for RadixNode<V> {
    fn drop(&mut self) {
        let mut below = std::mem::take(&mut self.children);
        while let Some(entry) = below.pop() {
            if let Some(mut node) = entry.value.node.and_then(Arc::into_inner) {
                below.append(&mut node.children);
            }
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct MerkleDictionary<V> {
    pub count: usize,
    #[serde(with = "children_wire")]
    pub children: Vec<Entry<Header<RadixNode<V>>>>,
}
impl<V> Default for MerkleDictionary<V> {
    fn default() -> Self {
        Self {
            count: 0,
            children: vec![],
        }
    }
}
fn first(s: &str) -> Result<&str, Error> {
    s.graphemes(true)
        .next()
        .ok_or_else(|| Error::InvalidKey("empty key".into()))
}
/// ASCII is its own normal form, and each of its characters but a CR before an
/// LF is a grapheme of its own.
fn plain(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii() && b != b'\r')
}
pub(crate) fn order(a: &str, b: &str) -> std::cmp::Ordering {
    if a.is_ascii() && b.is_ascii() {
        a.cmp(b)
    } else {
        a.nfc().cmp(b.nfc())
    }
}
pub(crate) fn eq(a: &str, b: &str) -> bool {
    order(a, b).is_eq()
}
fn common(a: &str, b: &str) -> (usize, usize) {
    if plain(a) && plain(b) {
        let shared = a.bytes().zip(b.bytes()).take_while(|(a, b)| a == b).count();
        return (shared, shared);
    }
    a.graphemes(true)
        .zip(b.graphemes(true))
        .take_while(|(a, b)| eq(a, b))
        .fold((0, 0), |(a, b), (x, y)| (a + x.len(), b + y.len()))
}
pub(crate) fn strip<'a>(key: &'a str, prefix: &str) -> Option<&'a str> {
    let (a, b) = common(prefix, key);
    if a == prefix.len() {
        Some(&key[b..])
    } else {
        None
    }
}
fn loaded<V: Serialize>(h: &Header<RadixNode<V>>) -> Result<&RadixNode<V>, Error> {
    loaded_with_keys(h, &())
}
fn loaded_with_keys<'a, V: Serialize>(
    h: &'a Header<RadixNode<V>>,
    keys: &dyn crate::KeyProvider,
) -> Result<&'a RadixNode<V>, Error> {
    let key = h
        .encryption_info
        .as_ref()
        .and_then(|i| keys.key(&i.key_hash));
    h.bytes(key.as_ref())?;
    h.node
        .as_deref()
        .ok_or_else(|| Error::MissingContent(h.raw_cid.clone()))
}
fn commit<V: Serialize>(
    encryption: Option<&crate::EncryptionInfo>,
    node: RadixNode<V>,
    keys: &dyn crate::KeyProvider,
) -> Result<Header<RadixNode<V>>, Error> {
    match encryption {
        Some(info) => Header::encrypted(node, &keys.key(&info.key_hash).ok_or(Error::Encryption)?),
        None => Header::new(node),
    }
}
fn sort<V>(children: &mut [Entry<Header<RadixNode<V>>>]) {
    children.sort_by(|a, b| order(&a.key, &b.key))
}
#[derive(Clone, Debug)]
pub enum Transform<V> {
    Insert(V),
    Update(V),
    Delete,
}
type Load<'a, V> = dyn FnMut(&Header<RadixNode<V>>) -> Result<Arc<RadixNode<V>>, Error> + 'a;
/// Operations under way on a dictionary. A node is loaded, and checked against
/// its commitment, when the first of them comes to it; those they came to are
/// committed to once, when all are done.
struct Edit<V> {
    count: usize,
    children: Vec<Entry<Branch<V>>>,
    loads: Vec<Loaded<V>>,
}
enum Branch<V> {
    Closed(Header<RadixNode<V>>, Place),
    Open(Box<Opened<V>>),
}
struct Opened<V> {
    encryption_info: Option<crate::EncryptionInfo>,
    prefix: String,
    value: Option<V>,
    children: Vec<Entry<Branch<V>>>,
}
/// Where a node was before any operation: which child of which loaded node.
#[derive(Clone, Copy)]
struct Place {
    parent: Option<usize>,
    child: usize,
}
impl<V> Drop for Opened<V> {
    fn drop(&mut self) {
        let mut below = std::mem::take(&mut self.children);
        while let Some(entry) = below.pop() {
            if let Branch::Open(mut node) = entry.value {
                below.append(&mut node.children);
            }
        }
    }
}
struct Loaded<V> {
    node: Arc<RadixNode<V>>,
    place: Place,
}
fn closed<V: Clone>(
    children: &[Entry<Header<RadixNode<V>>>],
    parent: Option<usize>,
) -> Vec<Entry<Branch<V>>> {
    let place = |child| Place { parent, child };
    let children = children.iter().enumerate();
    children
        .map(|(i, e)| Entry {
            key: e.key.clone(),
            value: Branch::Closed(e.value.clone(), place(i)),
        })
        .collect()
}
fn close<V: Serialize>(
    children: Vec<Entry<Branch<V>>>,
    keys: &dyn crate::KeyProvider,
) -> Result<Vec<Entry<Header<RadixNode<V>>>>, Error> {
    let mut closed = vec![];
    for Entry { key, value } in children {
        let value = match value {
            Branch::Closed(header, _) => header,
            Branch::Open(mut node) => {
                let encryption = node.encryption_info.take();
                let children = std::mem::take(&mut node.children);
                let node = RadixNode {
                    prefix: std::mem::take(&mut node.prefix),
                    value: node.value.take(),
                    children: crate::deep(|| close(children, keys))?,
                };
                commit(encryption.as_ref(), node, keys)?
            }
        };
        closed.push(Entry { key, value });
    }
    sort(&mut closed);
    Ok(closed)
}
impl<V: Clone + Serialize> Edit<V> {
    fn new(dictionary: &MerkleDictionary<V>) -> Self {
        Self {
            count: dictionary.count,
            children: closed(&dictionary.children, None),
            loads: vec![],
        }
    }
    fn close(self, keys: &dyn crate::KeyProvider) -> Result<MerkleDictionary<V>, Error> {
        Ok(MerkleDictionary {
            count: self.count,
            children: close(self.children, keys)?,
        })
    }
    /// The dictionary before, with those nodes alone that were loaded.
    fn witness(&self, before: &MerkleDictionary<V>) -> MerkleDictionary<V> {
        let bare = |children: &[Entry<Header<RadixNode<V>>>]| -> Vec<_> {
            let bare = children.iter().map(|e| Entry {
                key: e.key.clone(),
                value: e.value.removing_node(),
            });
            bare.collect()
        };
        let mut children = bare(&before.children);
        let mut nodes: Vec<_> = self
            .loads
            .iter()
            .map(|load| RadixNode {
                prefix: load.node.prefix.clone(),
                value: load.node.value.clone(),
                children: bare(&load.node.children),
            })
            .collect();
        // A node was loaded after the one it is a child of.
        while let Some(node) = nodes.pop() {
            let Place { parent, child } = self.loads[nodes.len()].place;
            let siblings = parent.map_or(&mut children, |parent| &mut nodes[parent].children);
            siblings[child].value.node = Some(Arc::new(node));
        }
        MerkleDictionary {
            count: before.count,
            children,
        }
    }
    fn apply(&mut self, key: &str, op: &Transform<V>, load: &mut Load<'_, V>) -> Result<(), Error> {
        let leading = first(key)?;
        match self.children.iter().position(|e| eq(&e.key, leading)) {
            Some(i) => {
                if !mutate(&mut self.children[i].value, key, op, &mut self.loads, load)? {
                    self.children.remove(i);
                }
            }
            None => self.children.push(leaf(key, key, op)?),
        }
        let count = match op {
            Transform::Insert(_) => self.count.checked_add(1),
            Transform::Update(_) => Some(self.count),
            Transform::Delete => self.count.checked_sub(1),
        };
        self.count = count.ok_or_else(|| Error::InvalidKey("count out of range".into()))?;
        Ok(())
    }
}
/// The new child `remaining` leads to, which only an insertion makes.
fn leaf<V: Clone>(
    key: &str,
    remaining: &str,
    op: &Transform<V>,
) -> Result<Entry<Branch<V>>, Error> {
    let Transform::Insert(value) = op else {
        return Err(Error::InvalidKey(key.into()));
    };
    Ok(Entry {
        key: first(remaining)?.into(),
        value: Branch::Open(Box::new(Opened {
            encryption_info: None,
            prefix: remaining.into(),
            value: Some(value.clone()),
            children: vec![],
        })),
    })
}
fn open<'a, V: Clone>(
    branch: &'a mut Branch<V>,
    loads: &mut Vec<Loaded<V>>,
    load: &mut Load<'_, V>,
) -> Result<&'a mut Opened<V>, Error> {
    if let Branch::Closed(header, place) = branch {
        let (node, place) = (load(header)?, *place);
        *branch = Branch::Open(Box::new(Opened {
            encryption_info: header.encryption_info.clone(),
            prefix: node.prefix.clone(),
            value: node.value.clone(),
            children: closed(&node.children, Some(loads.len())),
        }));
        loads.push(Loaded { node, place });
    }
    match branch {
        Branch::Open(node) => Ok(node),
        Branch::Closed(..) => unreachable!("opened above"),
    }
}
/// Whether anything is left of the node.
fn mutate<V: Clone>(
    branch: &mut Branch<V>,
    key: &str,
    op: &Transform<V>,
    loads: &mut Vec<Loaded<V>>,
    load: &mut Load<'_, V>,
) -> Result<bool, Error> {
    let invalid = || Error::InvalidKey(key.into());
    let node = open(branch, loads, load)?;
    let (shared, key_shared) = common(&node.prefix, key);
    let remaining = &key[key_shared..];
    if shared < node.prefix.len() {
        let Transform::Insert(value) = op else {
            return Err(invalid());
        };
        let lower = Opened {
            encryption_info: None,
            prefix: node.prefix[shared..].into(),
            value: node.value.take(),
            children: std::mem::take(&mut node.children),
        };
        node.prefix = key[..key_shared].into();
        node.children.push(Entry {
            key: first(&lower.prefix)?.into(),
            value: Branch::Open(Box::new(lower)),
        });
        if remaining.is_empty() {
            node.value = Some(value.clone());
        } else {
            node.children.push(leaf(key, remaining, op)?);
        }
        return Ok(true);
    }
    if remaining.is_empty() {
        node.value = match (op, &node.value) {
            (Transform::Insert(v), None) | (Transform::Update(v), Some(_)) => Some(v.clone()),
            (Transform::Delete, Some(_)) => None,
            _ => return Err(invalid()),
        };
    } else {
        let leading = first(remaining)?;
        match node.children.iter().position(|e| eq(&e.key, leading)) {
            Some(i) => {
                if !crate::deep(|| mutate(&mut node.children[i].value, remaining, op, loads, load))?
                {
                    node.children.remove(i);
                }
            }
            None => node.children.push(leaf(remaining, remaining, op)?),
        }
    }
    if node.value.is_none() && node.children.len() < 2 {
        let Some(mut only) = node.children.pop() else {
            return Ok(false);
        };
        let child = open(&mut only.value, loads, load)?;
        node.prefix.push_str(&child.prefix);
        node.value = child.value.take();
        node.children = std::mem::take(&mut child.children);
    }
    Ok(true)
}
impl<V: Clone + Serialize> MerkleDictionary<V> {
    pub fn get(&self, key: &str) -> Result<Option<&V>, Error> {
        self.get_with_keys(key, &())
    }
    pub fn get_with_keys(
        &self,
        key: &str,
        keys: &dyn crate::KeyProvider,
    ) -> Result<Option<&V>, Error> {
        if key.is_empty() {
            return Ok(None);
        }
        match self
            .children
            .iter()
            .find(|e| eq(&e.key, first(key).unwrap()))
        {
            Some(e) => get_node(loaded_with_keys(&e.value, keys)?, key, keys),
            None => Ok(None),
        }
    }
    pub fn inserting(&self, key: &str, value: V) -> Result<Self, Error> {
        self.apply(key, Transform::Insert(value))
    }
    pub fn updating(&self, key: &str, value: V) -> Result<Self, Error> {
        self.apply(key, Transform::Update(value))
    }
    pub fn deleting(&self, key: &str) -> Result<Self, Error> {
        self.apply(key, Transform::Delete)
    }
    pub fn apply(&self, key: &str, op: Transform<V>) -> Result<Self, Error> {
        self.apply_with_keys(key, op, &())
    }
    pub fn apply_with_keys(
        &self,
        key: &str,
        op: Transform<V>,
        keys: &dyn crate::KeyProvider,
    ) -> Result<Self, Error> {
        self.transform_with_keys(&BTreeMap::from([(key.to_owned(), op)]), keys)
    }
    /// Batch operations are transactional: failed operations leave the original untouched.
    pub fn transform(&self, ops: &BTreeMap<String, Transform<V>>) -> Result<Self, Error> {
        self.transform_with_keys(ops, &())
    }
    pub fn entries(&self) -> Result<BTreeMap<String, V>, Error> {
        let mut out = BTreeMap::new();
        for e in &self.children {
            collect(loaded(&e.value)?, "", &mut out)?
        }
        Ok(out)
    }
    pub fn sorted_entries(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, V)>, Error> {
        fn before(prefix: &str, after: Option<&str>) -> bool {
            after.is_some_and(|a| {
                let p: String = prefix.nfc().collect();
                let a: String = a.nfc().collect();
                p < a && !a.starts_with(&p)
            })
        }
        fn walk<V: Clone + Serialize>(
            children: &[Entry<Header<RadixNode<V>>>],
            prefix: &str,
            after: Option<&str>,
            limit: usize,
            out: &mut Vec<(String, V)>,
        ) -> Result<(), Error> {
            let mut sorted: Vec<_> = children.iter().collect();
            sorted.sort_by(|a, b| order(&a.key, &b.key));
            for e in sorted {
                if out.len() >= limit {
                    break;
                }
                if before(&(prefix.to_owned() + &e.key), after) {
                    continue;
                }
                let node = loaded(&e.value)?;
                let path = prefix.to_owned() + &node.prefix;
                if let Some(value) = node
                    .value
                    .as_ref()
                    .filter(|_| after.is_none_or(|a| path.nfc().cmp(a.nfc()).is_gt()))
                {
                    out.push((path.clone(), value.clone()));
                }
                crate::deep(|| walk(&node.children, &path, after, limit, out))?;
            }
            Ok(())
        }
        let mut entries = Vec::new();
        walk(&self.children, "", after, limit, &mut entries)?;
        Ok(entries)
    }
    /// Serialize this boundary, excluding any application-owned leaf headers.
    pub fn serialize_volume(&self) -> Result<SerializedVolume, Error> {
        let root = Header::new(self.clone())?;
        let mut entries = BTreeMap::from([(root.raw_cid.clone(), root.bytes(None)?)]);
        for child in &self.children {
            store_node(&child.value, &mut entries)?
        }
        Ok(SerializedVolume::new(root.raw_cid, entries))
    }
    /// Membership/nonmembership sparse proof. Root and every decisive radix node remain loaded.
    pub fn proof(&self, key: &str) -> Result<Self, Error> {
        let mut proof = self.clone();
        for entry in &mut proof.children {
            entry.value = if !key.is_empty() && eq(&entry.key, first(key)?) {
                proof_node(&entry.value, key)?
            } else {
                entry.value.removing_node()
            };
        }
        Ok(proof)
    }
}
fn get_node<'a, V: Serialize>(
    node: &'a RadixNode<V>,
    key: &str,
    keys: &dyn crate::KeyProvider,
) -> Result<Option<&'a V>, Error> {
    let Some(remaining) = strip(key, &node.prefix) else {
        return Ok(None);
    };
    if remaining.is_empty() {
        return Ok(node.value.as_ref());
    }
    match node
        .children
        .iter()
        .find(|e| eq(&e.key, first(remaining).unwrap()))
    {
        Some(e) => crate::deep(|| get_node(loaded_with_keys(&e.value, keys)?, remaining, keys)),
        None => Ok(None),
    }
}
fn collect<V: Clone + Serialize>(
    node: &RadixNode<V>,
    prefix: &str,
    out: &mut BTreeMap<String, V>,
) -> Result<(), Error> {
    let key = prefix.to_string() + &node.prefix;
    if let Some(v) = &node.value {
        out.insert(key.clone(), v.clone());
    }
    for child in &node.children {
        crate::deep(|| collect(loaded(&child.value)?, &key, out))?
    }
    Ok(())
}
fn store_node<V: Serialize>(
    h: &Header<RadixNode<V>>,
    out: &mut BTreeMap<String, Vec<u8>>,
) -> Result<(), Error> {
    out.insert(h.raw_cid.clone(), h.bytes(None)?);
    for e in &loaded(h)?.children {
        crate::deep(|| store_node(&e.value, out))?
    }
    Ok(())
}
fn proof_node<V: Clone + Serialize>(
    h: &Header<RadixNode<V>>,
    key: &str,
) -> Result<Header<RadixNode<V>>, Error> {
    let mut node = loaded(h)?.clone();
    let remaining = strip(key, &node.prefix).unwrap_or("");
    for entry in &mut node.children {
        entry.value = if !remaining.is_empty() && eq(&entry.key, first(remaining)?) {
            crate::deep(|| proof_node(&entry.value, remaining))?
        } else {
            entry.value.removing_node()
        };
    }
    let mut result = h.clone();
    result.node = Some(Arc::new(node));
    Ok(result)
}
impl<V: Clone + Serialize + DeserializeOwned> MerkleDictionary<V> {
    pub fn resolve_key(&self, key: &str, source: &impl ContentSource) -> Result<Self, Error> {
        let mut out = self.clone();
        if key.is_empty() {
            return Ok(out);
        }
        for e in &mut out.children {
            if eq(&e.key, first(key)?) {
                e.value = resolve_node(&e.value, Some(key), source)?
            }
        }
        Ok(out)
    }
    pub fn resolve_all(&self, source: &impl ContentSource) -> Result<Self, Error> {
        let mut out = self.clone();
        for e in &mut out.children {
            e.value = resolve_node(&e.value, None, source)?
        }
        Ok(out)
    }
    /// `resolve_key` for each of `keys`, and the values they have. A node that
    /// many of them share is loaded and checked once.
    pub fn resolve_keys<'k>(
        &self,
        keys: impl IntoIterator<Item = &'k str>,
        source: &impl ContentSource,
    ) -> Result<(Self, BTreeMap<String, V>), Error> {
        let mut out = self.clone();
        let mut values = BTreeMap::new();
        let keys = keys.into_iter().map(|key| (key, key)).collect();
        resolve_children(&mut out.children, keys, source, &mut values)?;
        Ok((out, values))
    }
}
/// `keys` in full, each with what is left of it here.
fn resolve_children<V: Clone + Serialize + DeserializeOwned>(
    children: &mut [Entry<Header<RadixNode<V>>>],
    keys: Vec<(&str, &str)>,
    source: &impl ContentSource,
    values: &mut BTreeMap<String, V>,
) -> Result<(), Error> {
    let mut below: Vec<(usize, Vec<(&str, &str)>)> = vec![];
    for (key, remaining) in keys {
        let Ok(leading) = first(remaining) else {
            continue;
        };
        let Some(child) = children.iter().position(|e| eq(&e.key, leading)) else {
            continue;
        };
        match below.iter_mut().find(|(i, _)| *i == child) {
            Some((_, keys)) => keys.push((key, remaining)),
            None => below.push((child, vec![(key, remaining)])),
        }
    }
    for (child, keys) in below {
        let header = &mut children[child].value;
        *header = header.resolve(source, None)?;
        let mut node = RadixNode::clone(header.node.as_deref().unwrap());
        let mut deeper = vec![];
        for (key, remaining) in keys {
            match strip(remaining, &node.prefix) {
                Some("") => {
                    if let Some(value) = &node.value {
                        values.insert(key.to_owned(), value.clone());
                    }
                }
                Some(rest) => deeper.push((key, rest)),
                None => {}
            }
        }
        crate::deep(|| resolve_children(&mut node.children, deeper, source, values))?;
        header.node = Some(Arc::new(node));
    }
    Ok(())
}
fn resolve_node<V: Clone + Serialize + DeserializeOwned>(
    h: &Header<RadixNode<V>>,
    key: Option<&str>,
    source: &impl ContentSource,
) -> Result<Header<RadixNode<V>>, Error> {
    let mut out = h.resolve(source, None)?;
    let mut node = loaded(&out)?.clone();
    let remaining = key.and_then(|k| strip(k, &node.prefix));
    for e in &mut node.children {
        if key.is_none()
            || remaining.is_some_and(|r| !r.is_empty() && first(r).is_ok_and(|c| eq(c, &e.key)))
        {
            e.value = crate::deep(|| resolve_node(&e.value, remaining, source))?
        }
    }
    out.node = Some(Arc::new(node));
    Ok(out)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn canonical_insert_and_delete() {
        let entries = [("cat", 1), ("car", 2), ("cab", 3), ("c", 4), ("dog", 5)];
        let mut a = MerkleDictionary::default();
        for (k, v) in entries {
            a = a.inserting(k, v).unwrap()
        }
        let mut b = MerkleDictionary::default();
        for (k, v) in entries.into_iter().rev() {
            b = b.inserting(k, v).unwrap()
        }
        assert_eq!(
            Header::new(a.clone()).unwrap().raw_cid,
            Header::new(b.clone()).unwrap().raw_cid
        );
        assert_eq!(a.count, 5);
        assert!(a.inserting("car", 9).is_err());
        assert!(a.deleting("ca").is_err());
        a = a
            .deleting("car")
            .unwrap()
            .deleting("cab")
            .unwrap()
            .deleting("c")
            .unwrap();
        let expected = MerkleDictionary::default()
            .inserting("cat", 1)
            .unwrap()
            .inserting("dog", 5)
            .unwrap();
        assert_eq!(
            Header::new(a).unwrap().raw_cid,
            Header::new(expected).unwrap().raw_cid
        );
    }
    #[test]
    fn sparse_proof_and_resolve() {
        let full = MerkleDictionary::default()
            .inserting("cat", 1)
            .unwrap()
            .inserting("car", 2)
            .unwrap()
            .inserting("dog", 3)
            .unwrap();
        let volume = full.serialize_volume().unwrap();
        volume.validate().unwrap();
        let proof = full.proof("cat").unwrap();
        assert_eq!(proof.get("cat").unwrap(), Some(&1));
        assert!(proof.get("dog").is_err());
        assert_eq!(
            Header::new(full.clone()).unwrap().raw_cid,
            Header::new(proof.clone()).unwrap().raw_cid
        );
        let resolved = proof.resolve_key("dog", &volume.entries).unwrap();
        assert_eq!(resolved.get("dog").unwrap(), Some(&3));
        let absent = full.proof("can").unwrap();
        assert!(absent.get("can").unwrap().is_none());
        assert!(full.inserting("", 0).is_err());
    }
}

type Children<V> = Vec<Entry<Header<RadixNode<V>>>>;
mod children_wire {
    use super::*;
    pub fn serialize<V, S: serde::Serializer>(
        v: &[Entry<Header<RadixNode<V>>>],
        s: S,
    ) -> Result<S::Ok, S::Error> {
        let mut sorted: Vec<_> = v.iter().collect();
        sorted.sort_by(|a, b| order(&a.key, &b.key));
        sorted.serialize(s)
    }
    pub fn deserialize<'de, V, D: serde::Deserializer<'de>>(d: D) -> Result<Children<V>, D::Error> {
        let entries = Vec::<Entry<Header<RadixNode<V>>>>::deserialize(d)?;
        let mut result: Vec<Entry<Header<RadixNode<V>>>> = Vec::new();
        for mut e in entries {
            let Some(first) = e.key.graphemes(true).next() else {
                continue;
            };
            let key = first.to_string();
            if result.iter().any(|e| eq(&e.key, &key)) {
                return Err(serde::de::Error::custom("duplicate child key"));
            }
            e.key = key;
            result.push(e)
        }
        Ok(result)
    }
}

impl<V: Clone + Serialize + DeserializeOwned> MerkleDictionary<V> {
    /// Produce a sparse write witness including every sibling needed for canonical collapse.
    pub fn prove_transforms(
        &self,
        ops: &BTreeMap<String, Transform<V>>,
        source: &impl ContentSource,
    ) -> Result<Self, Error> {
        Ok(self.edit(ops, source)?.witness(self))
    }
    /// The same witness, and what the operations make of it.
    pub fn prove_and_transform(
        &self,
        ops: &BTreeMap<String, Transform<V>>,
        source: &impl ContentSource,
    ) -> Result<(Self, Self), Error> {
        let edit = self.edit(ops, source)?;
        Ok((edit.witness(self), edit.close(&())?))
    }
    fn edit(
        &self,
        ops: &BTreeMap<String, Transform<V>>,
        source: &impl ContentSource,
    ) -> Result<Edit<V>, Error> {
        let mut load = |h: &Header<RadixNode<V>>| Ok(h.resolve(source, None)?.node.unwrap());
        let mut edit = Edit::new(self);
        for (key, op) in ops {
            edit.apply(key, op, &mut load)?;
        }
        Ok(edit)
    }
}
#[cfg(test)]
mod write_witness_tests {
    use super::*;
    #[test]
    fn batched_deletion_collapse_witness() {
        let t = MerkleDictionary::default()
            .inserting("ab", 1)
            .unwrap()
            .inserting("ac", 2)
            .unwrap()
            .inserting("ad", 3)
            .unwrap()
            .inserting("unrelated", 4)
            .unwrap();
        let volume = t.serialize_volume().unwrap();
        let ops = BTreeMap::from([
            ("ac".into(), Transform::Delete),
            ("ad".into(), Transform::Delete),
        ]);
        let proof = t.prove_transforms(&ops, &volume.entries).unwrap();
        assert!(proof.get("unrelated").is_err());
        assert_eq!(
            Header::new(proof.clone()).unwrap().raw_cid,
            Header::new(t.clone()).unwrap().raw_cid
        );
        assert_eq!(
            Header::new(proof.transform(&ops).unwrap()).unwrap().raw_cid,
            Header::new(t.transform(&ops).unwrap()).unwrap().raw_cid
        );
    }
}

impl<V: Clone + Serialize> MerkleDictionary<V> {
    /// Export available witness bytes. This sparse map is deliberately not a SerializedVolume.
    pub fn sparse_entries(&self) -> Result<BTreeMap<String, Vec<u8>>, Error> {
        fn collect<V: Serialize>(
            h: &Header<RadixNode<V>>,
            out: &mut BTreeMap<String, Vec<u8>>,
        ) -> Result<(), Error> {
            if let Some(node) = &h.node {
                out.insert(h.raw_cid.clone(), h.bytes(None)?);
                for e in &node.children {
                    crate::deep(|| collect(&e.value, out))?
                }
            }
            Ok(())
        }
        let root = Header::new(self.clone())?;
        let mut out = BTreeMap::from([(root.raw_cid.clone(), root.bytes(None)?)]);
        for e in &self.children {
            collect(&e.value, &mut out)?
        }
        Ok(out)
    }
}
impl<V: Clone + Serialize + DeserializeOwned> MerkleDictionary<V> {
    /// Authenticate a supplied sparse witness against a trusted root and read a key.
    pub fn verify_read(
        root: &str,
        key: &str,
        entries: &BTreeMap<String, Vec<u8>>,
    ) -> Result<Option<V>, Error> {
        for (cid, bytes) in entries {
            crate::validate_entry(cid, bytes)?
        }
        let header = Header::<Self>::from_cid(root)?.resolve(entries, None)?;
        let dictionary = header
            .node
            .as_deref()
            .ok_or_else(|| Error::MissingContent(root.into()))?
            .resolve_key(key, entries)?;
        Ok(dictionary.get(key)?.cloned())
    }
}

impl<V: Clone + Serialize> MerkleDictionary<V> {
    pub fn transform_with_keys(
        &self,
        ops: &BTreeMap<String, Transform<V>>,
        keys: &dyn crate::KeyProvider,
    ) -> Result<Self, Error> {
        let mut load = |h: &Header<RadixNode<V>>| {
            loaded_with_keys(h, keys)?;
            Ok(h.node.clone().unwrap())
        };
        let mut edit = Edit::new(self);
        for (key, op) in ops {
            edit.apply(key, op, &mut load)?;
        }
        edit.close(keys)
    }
    /// Encrypt radix structure selected by full key prefixes. Longer prefix overrides win.
    /// Leaf Header values are independently encrypted through `map_values_with_keys`.
    pub fn encrypt_prefixes(
        &self,
        plan: &BTreeMap<String, [u8; 32]>,
        keys: &dyn crate::KeyProvider,
    ) -> Result<Self, Error> {
        fn walk<V: Clone + Serialize>(
            h: &Header<RadixNode<V>>,
            prefix: &str,
            plan: &BTreeMap<String, [u8; 32]>,
            keys: &dyn crate::KeyProvider,
        ) -> Result<Header<RadixNode<V>>, Error> {
            let mut node = loaded_with_keys(h, keys)?.clone();
            let path = prefix.to_string() + &node.prefix;
            let selected = plan
                .iter()
                .filter(|(p, _)| strip(&path, p).is_some())
                .max_by_key(|(p, _)| p.graphemes(true).count())
                .map(|(_, k)| k);
            let mut changed = false;
            for e in &mut node.children {
                let old = e.value.raw_cid.clone();
                e.value = crate::deep(|| walk(&e.value, &path, plan, keys))?;
                changed |= old != e.value.raw_cid;
            }
            if let Some(key) = selected {
                Header::encrypted(node, key)
            } else if changed {
                commit(h.encryption_info.as_ref(), node, keys)
            } else {
                Ok(h.clone())
            }
        }
        let mut out = self.clone();
        for e in &mut out.children {
            e.value = walk(&e.value, "", plan, keys)?
        }
        Ok(out)
    }
    /// Transform nested leaf values while retaining encryption on every rewritten radix node.
    pub fn map_values_with_keys(
        &self,
        keys: &dyn crate::KeyProvider,
        mut transform: impl FnMut(&str, &V) -> Result<V, Error>,
    ) -> Result<Self, Error> {
        fn walk<V: Clone + Serialize, F: FnMut(&str, &V) -> Result<V, Error>>(
            h: &Header<RadixNode<V>>,
            prefix: &str,
            keys: &dyn crate::KeyProvider,
            f: &mut F,
        ) -> Result<Header<RadixNode<V>>, Error> {
            let mut node = loaded_with_keys(h, keys)?.clone();
            let path = prefix.to_string() + &node.prefix;
            if let Some(v) = &node.value {
                node.value = Some(f(&path, v)?)
            }
            for e in &mut node.children {
                e.value = crate::deep(|| walk(&e.value, &path, keys, f))?
            }
            if crate::cbor::encode(&node)? == crate::cbor::encode(loaded_with_keys(h, keys)?)? {
                let mut out = h.clone();
                out.node = Some(Arc::new(node));
                Ok(out)
            } else {
                commit(h.encryption_info.as_ref(), node, keys)
            }
        }
        let mut out = self.clone();
        for e in &mut out.children {
            e.value = walk(&e.value, "", keys, &mut transform)?
        }
        Ok(out)
    }
}
impl<V: Clone + Serialize + DeserializeOwned> MerkleDictionary<V> {
    pub fn resolve_all_with_keys(
        &self,
        source: &impl ContentSource,
        keys: &dyn crate::KeyProvider,
    ) -> Result<Self, Error> {
        fn walk<V: Clone + Serialize + DeserializeOwned>(
            h: &Header<RadixNode<V>>,
            source: &impl ContentSource,
            keys: &dyn crate::KeyProvider,
        ) -> Result<Header<RadixNode<V>>, Error> {
            let key = h
                .encryption_info
                .as_ref()
                .and_then(|i| keys.key(&i.key_hash));
            let mut out = h.resolve(source, key.as_ref())?;
            let mut node = loaded_with_keys(&out, keys)?.clone();
            for e in &mut node.children {
                e.value = crate::deep(|| walk(&e.value, source, keys))?
            }
            out.node = Some(Arc::new(node));
            Ok(out)
        }
        let mut out = self.clone();
        for e in &mut out.children {
            e.value = walk(&e.value, source, keys)?
        }
        Ok(out)
    }
}
#[cfg(test)]
mod encrypted_transform_tests {
    use super::*;
    #[test]
    fn mutations_preserve_encrypted_lineage_and_require_keys() {
        let plain = MerkleDictionary::default()
            .inserting("cat", 1u64)
            .unwrap()
            .inserting("car", 2)
            .unwrap()
            .inserting("dog", 3)
            .unwrap();
        let key = [7; 32];
        let hash = crate::EncryptionInfo::new(&key, &[0; 12]).key_hash;
        let keys = BTreeMap::from([(hash, key)]);
        let encrypted = plain
            .encrypt_prefixes(&BTreeMap::from([("c".into(), key)]), &())
            .unwrap();
        assert!(encrypted.children[0].value.encryption_info.is_some());
        assert!(encrypted.children[1].value.encryption_info.is_none());
        assert!(encrypted.get("cat").is_err());
        assert_eq!(encrypted.get_with_keys("cat", &keys).unwrap(), Some(&1));
        assert!(encrypted.updating("cat", 9).is_err());
        let changed = encrypted
            .apply_with_keys("cat", Transform::Update(9), &keys)
            .unwrap();
        assert!(changed.children[0].value.encryption_info.is_some());
        assert_eq!(changed.get_with_keys("cat", &keys).unwrap(), Some(&9));
        let h = crate::Volume::new(changed.clone()).unwrap();
        let stored = crate::volume::serialize_recursive(&h, &keys).unwrap();
        let bytes: BTreeMap<_, _> = stored.into_iter().flat_map(|v| v.entries).collect();
        let lazy: MerkleDictionary<u64> =
            crate::cbor::decode(&crate::cbor::encode(&changed).unwrap()).unwrap();
        assert_eq!(
            lazy.resolve_all_with_keys(&bytes, &keys)
                .unwrap()
                .get_with_keys("cat", &keys)
                .unwrap(),
            Some(&9)
        );
    }
}

impl<V: Clone + Serialize> MerkleDictionary<V> {
    /// Replace only materialized values, proving that the authenticated wire representation is unchanged.
    /// Missing branches remain missing; this is intended for hydrating nested header pointers.
    pub fn map_values_preserving_commitments(
        &self,
        keys: &dyn crate::KeyProvider,
        mut f: impl FnMut(&str, &V) -> Result<V, Error>,
    ) -> Result<Self, Error> {
        fn walk<V: Clone + Serialize, F: FnMut(&str, &V) -> Result<V, Error>>(
            h: &Header<RadixNode<V>>,
            prefix: &str,
            keys: &dyn crate::KeyProvider,
            f: &mut F,
        ) -> Result<Header<RadixNode<V>>, Error> {
            if h.node.is_none() {
                return Ok(h.clone());
            }
            let mut node = loaded_with_keys(h, keys)?.clone();
            let path = prefix.to_owned() + &node.prefix;
            if let Some(v) = &node.value {
                node.value = Some(f(&path, v)?)
            }
            for e in &mut node.children {
                e.value = crate::deep(|| walk(&e.value, &path, keys, f))?
            }
            let mut out = h.clone();
            out.node = Some(Arc::new(node));
            loaded_with_keys(&out, keys)?;
            Ok(out)
        }
        let mut out = self.clone();
        for e in &mut out.children {
            e.value = walk(&e.value, "", keys, &mut f)?
        }
        Ok(out)
    }
}
impl<V: Clone + Serialize + DeserializeOwned> MerkleDictionary<V> {
    pub fn resolve_key_with_keys(
        &self,
        key: &str,
        source: &impl ContentSource,
        keys: &dyn crate::KeyProvider,
    ) -> Result<Self, Error> {
        fn walk<V: Clone + Serialize + DeserializeOwned>(
            h: &Header<RadixNode<V>>,
            path: &str,
            source: &impl ContentSource,
            keys: &dyn crate::KeyProvider,
        ) -> Result<Header<RadixNode<V>>, Error> {
            let key = h
                .encryption_info
                .as_ref()
                .and_then(|i| keys.key(&i.key_hash));
            let mut out = h.resolve(source, key.as_ref())?;
            let mut node = loaded_with_keys(&out, keys)?.clone();
            if let Some(rest) = strip(path, &node.prefix) {
                if !rest.is_empty() {
                    for e in &mut node.children {
                        if eq(&e.key, first(rest)?) {
                            e.value = crate::deep(|| walk(&e.value, rest, source, keys))?
                        }
                    }
                }
            }
            out.node = Some(Arc::new(node));
            Ok(out)
        }
        let mut out = self.clone();
        if key.is_empty() {
            return Ok(out);
        }
        for e in &mut out.children {
            if eq(&e.key, first(key)?) {
                e.value = walk(&e.value, key, source, keys)?
            }
        }
        Ok(out)
    }
}
impl<V: Clone + Serialize + DeserializeOwned> MerkleDictionary<V> {
    /// Hydrate only the sorted cursor window. Nested header values remain lazy.
    pub fn resolve_range_with_keys(
        &self,
        after: Option<&str>,
        limit: usize,
        source: &impl ContentSource,
        keys: &dyn crate::KeyProvider,
    ) -> Result<Self, Error> {
        fn before(prefix: &str, after: Option<&str>) -> bool {
            after.is_some_and(|a| {
                let p: String = prefix.nfc().collect();
                let a: String = a.nfc().collect();
                p < a && !a.starts_with(&p)
            })
        }
        fn walk<V: Clone + Serialize + DeserializeOwned>(
            h: &Header<RadixNode<V>>,
            prefix: &str,
            after: Option<&str>,
            left: &mut usize,
            source: &impl ContentSource,
            keys: &dyn crate::KeyProvider,
        ) -> Result<Header<RadixNode<V>>, Error> {
            if *left == 0 {
                return Ok(h.clone());
            }
            let key = h
                .encryption_info
                .as_ref()
                .and_then(|i| keys.key(&i.key_hash));
            let mut out = h.resolve(source, key.as_ref())?;
            let mut node = loaded_with_keys(&out, keys)?.clone();
            let path = prefix.to_owned() + &node.prefix;
            if node.value.is_some()
                && after
                    .is_none_or(|a| path.nfc().collect::<String>() > a.nfc().collect::<String>())
            {
                *left -= 1;
            }
            sort(&mut node.children);
            for e in &mut node.children {
                if *left == 0 {
                    break;
                }
                if !before(&(path.clone() + &e.key), after) {
                    e.value = crate::deep(|| walk(&e.value, &path, after, left, source, keys))?
                }
            }
            out.node = Some(Arc::new(node));
            Ok(out)
        }
        let mut out = self.clone();
        let mut left = limit;
        sort(&mut out.children);
        for e in &mut out.children {
            if left == 0 {
                break;
            }
            if !before(&e.key, after) {
                e.value = walk(&e.value, "", after, &mut left, source, keys)?
            }
        }
        Ok(out)
    }
    /// Include authenticated collapse siblings for a keyed batch without exposing unrelated branches.
    pub fn prove_transforms_with_keys(
        &self,
        ops: &BTreeMap<String, Transform<V>>,
        source: &impl ContentSource,
        keys: &dyn crate::KeyProvider,
    ) -> Result<Self, Error> {
        fn hydrate<V: Clone + Serialize + DeserializeOwned>(
            h: &mut Header<RadixNode<V>>,
            cid: &str,
            source: &impl ContentSource,
            keys: &dyn crate::KeyProvider,
        ) -> Result<bool, Error> {
            if h.raw_cid == cid && h.node.is_none() {
                let key = h
                    .encryption_info
                    .as_ref()
                    .and_then(|i| keys.key(&i.key_hash));
                *h = h.resolve(source, key.as_ref())?;
                return Ok(true);
            }
            if h.node.is_none() {
                return Ok(false);
            }
            let mut node = loaded_with_keys(h, keys)?.clone();
            let mut found = false;
            for e in &mut node.children {
                found |= crate::deep(|| hydrate(&mut e.value, cid, source, keys))?
            }
            if found {
                h.node = Some(Arc::new(node))
            }
            Ok(found)
        }
        let mut out = self.clone();
        for e in &mut out.children {
            e.value = e.value.removing_node()
        }
        loop {
            match out.transform_with_keys(ops, keys) {
                Ok(_) => return Ok(out),
                Err(Error::MissingContent(cid)) => {
                    let mut found = false;
                    for e in &mut out.children {
                        found |= hydrate(&mut e.value, &cid, source, keys)?
                    }
                    if !found {
                        return Err(Error::MissingContent(cid));
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }
}
impl<V: Clone + Serialize> MerkleDictionary<V> {
    pub fn entries_with_keys(
        &self,
        keys: &dyn crate::KeyProvider,
    ) -> Result<BTreeMap<String, V>, Error> {
        fn collect<V: Clone + Serialize>(
            h: &Header<RadixNode<V>>,
            prefix: &str,
            keys: &dyn crate::KeyProvider,
            out: &mut BTreeMap<String, V>,
        ) -> Result<(), Error> {
            let node = loaded_with_keys(h, keys)?;
            let path = prefix.to_owned() + &node.prefix;
            if let Some(v) = &node.value {
                out.insert(path.clone(), v.clone());
            }
            for e in &node.children {
                crate::deep(|| collect(&e.value, &path, keys, out))?
            }
            Ok(())
        }
        let mut out = BTreeMap::new();
        for e in &self.children {
            collect(&e.value, "", keys, &mut out)?
        }
        Ok(out)
    }
}
