//! Current-generation membership for navigation rows. The row checksum alone
//! cannot distinguish a valid row replayed from an earlier SQLite transaction.
//! The published header commits to a fixed 64×64 directory of sparse leaves.
//! Readers verify and cache only the leaves and directories they actually use.
use super::{params, Connection, NavDraft, NavPatch, NavSeal, OptionalExtension};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};

const FANOUT: usize = 64;
const LEAVES: usize = FANOUT * FANOUT;
const DIGEST: usize = 16;
const ENTRY: usize = 8 + DIGEST;
const DIRECTORY: usize = FANOUT * DIGEST;
const ROOT_BYTES: usize = 8 + DIRECTORY;
// An independent bound on one witness read, even if an on-disk leaf is damaged.
const MAX_LEAF: usize = 4096 * ENTRY;
const EMPTY: [u8; DIGEST] = [0; DIGEST];

pub(super) const SCHEMA: &str =
    "CREATE TABLE IF NOT EXISTS nav_membership(id INTEGER PRIMARY KEY,data BLOB NOT NULL)";
pub(super) const ROOT_KEY: &str = "nav_membership_v1";
pub(super) type Root = [u8; DIRECTORY];

fn truncated(hash: Sha256) -> [u8; DIGEST] {
    hash.finalize()[..DIGEST].try_into().unwrap()
}

pub(super) fn header_digest(fields: &[&[u8]]) -> String {
    let mut hash = Sha256::new();
    for field in fields {
        hash.update((field.len() as u64).to_le_bytes());
        hash.update(field);
    }
    format!("v1-{:032x}", u128::from_be_bytes(truncated(hash)))
}

fn page_digest(key: usize, data: &[u8]) -> [u8; DIGEST] {
    let mut hash = Sha256::new();
    hash.update(b"navigation-membership-page-v1");
    hash.update((key as u64).to_le_bytes());
    hash.update(data);
    truncated(hash)
}

fn row_digest(id: i64, parent: i64, name: &str, allocated: i64, rollup: &[u8]) -> [u8; DIGEST] {
    let mut hash = Sha256::new();
    hash.update(b"navigation-membership-row-v1");
    hash.update(id.to_le_bytes());
    hash.update(parent.to_le_bytes());
    hash.update(allocated.to_le_bytes());
    hash.update((name.len() as u64).to_le_bytes());
    hash.update(name.as_bytes());
    hash.update(rollup);
    truncated(hash)
}

fn leaf_key(id: i64) -> usize {
    // Mix high and low bits of the stable navigation ID before sharding.
    let id = id as u64;
    let spread = (id ^ (id >> 32)).wrapping_mul(0xd6e8feb86659fd93);
    ((spread ^ (spread >> 32)) as usize) & (LEAVES - 1)
}

fn group_key(group: usize) -> usize {
    LEAVES + group
}

#[cfg(test)]
pub(super) fn witness_keys(id: i64) -> [usize; 2] {
    let leaf = leaf_key(id);
    [leaf, group_key(leaf / FANOUT)]
}

fn slot(index: usize) -> std::ops::Range<usize> {
    (index * DIGEST)..((index + 1) * DIGEST)
}

pub(super) fn encode_root(root: &Root, count: usize) -> [u8; ROOT_BYTES] {
    let mut bytes = [0; ROOT_BYTES];
    bytes[..8].copy_from_slice(&(count as u64).to_le_bytes());
    bytes[8..].copy_from_slice(root);
    bytes
}

pub(super) fn read_root(connection: &Connection) -> Result<Option<[u8; ROOT_BYTES]>, String> {
    let data: Option<Vec<u8>> = connection
        .prepare_cached(
            "SELECT value FROM metadata WHERE key=?1 AND typeof(value)='blob' AND length(value)=?2",
        )
        .and_then(|mut statement| {
            statement
                .query_row(params![ROOT_KEY, ROOT_BYTES], |row| row.get(0))
                .optional()
        })
        .map_err(|error| error.to_string())?;
    Ok(data.and_then(|data| data.try_into().ok()))
}

pub(super) fn decode_root(bytes: &[u8; ROOT_BYTES]) -> (Root, usize) {
    let count = u64::from_le_bytes(bytes[..8].try_into().unwrap());
    (
        bytes[8..].try_into().unwrap(),
        usize::try_from(count).unwrap_or(usize::MAX),
    )
}

fn read_page(connection: &Connection, key: usize, maximum: usize) -> Result<Vec<u8>, String> {
    connection
        .prepare_cached("SELECT data FROM nav_membership WHERE id=?1 AND typeof(data)='blob' AND length(data)<=?2")
        .and_then(|mut statement| statement.query_row(params![key, maximum], |row| row.get(0)))
        .map_err(|error| format!("Missing or damaged navigation membership witness: {error}"))
}

fn entry_offset(leaf: &[u8], id: i64) -> Option<usize> {
    let mut lower = 0;
    let mut upper = leaf.len() / ENTRY;
    while lower < upper {
        let middle = (lower + upper) / 2;
        let offset = middle * ENTRY;
        let key = i64::from_le_bytes(leaf[offset..offset + 8].try_into().unwrap());
        match key.cmp(&id) {
            std::cmp::Ordering::Less => lower = middle + 1,
            std::cmp::Ordering::Greater => upper = middle,
            std::cmp::Ordering::Equal => return Some(offset + 8),
        }
    }
    None
}

#[derive(Default)]
struct Witnesses {
    groups: HashMap<usize, Root>,
    leaves: HashMap<usize, Vec<u8>>,
}

pub(super) struct Membership {
    root: Root,
    witnesses: RefCell<Witnesses>,
}

impl Membership {
    pub(super) fn new(root: Root) -> Self {
        Self {
            root,
            witnesses: RefCell::new(Witnesses::default()),
        }
    }

    pub(super) fn verify(
        &self,
        connection: &Connection,
        id: i64,
        parent: i64,
        name: &str,
        allocated: i64,
        rollup: &[u8],
    ) -> Result<(), String> {
        let leaf = leaf_key(id);
        let group = leaf / FANOUT;
        let mut witnesses = self.witnesses.borrow_mut();
        if !witnesses.leaves.contains_key(&leaf) {
            let directory = match witnesses.groups.entry(group) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let expected = &self.root[slot(group)];
                    if expected == EMPTY {
                        return Err("Uncommitted navigation membership group".into());
                    }
                    let key = group_key(group);
                    let directory: Root = read_page(connection, key, DIRECTORY)?
                        .try_into()
                        .map_err(|_| "Invalid navigation membership group size")?;
                    if page_digest(key, &directory) != expected {
                        return Err("Stale or invalid navigation membership group".into());
                    }
                    entry.insert(directory)
                }
            };
            let expected = &directory[slot(leaf % FANOUT)];
            if expected == EMPTY {
                return Err("Uncommitted navigation membership leaf".into());
            }
            let data = read_page(connection, leaf, MAX_LEAF)?;
            if data.is_empty() || data.len() % ENTRY != 0 || page_digest(leaf, &data) != expected {
                return Err("Stale or invalid navigation membership leaf".into());
            }
            witnesses.leaves.insert(leaf, data);
        }
        let data = &witnesses.leaves[&leaf];
        let offset = entry_offset(data, id).ok_or("Uncommitted navigation row")?;
        if row_digest(id, parent, name, allocated, rollup) != data[offset..offset + DIGEST] {
            return Err("Stale or invalid navigation row membership".into());
        }
        Ok(())
    }

    pub(super) fn patch(
        self,
        connection: &Connection,
        seal: &NavSeal,
        patches: &[NavPatch<'_>],
    ) -> Result<Root, String> {
        let Self {
            mut root,
            witnesses,
        } = self;
        if patches.is_empty() {
            return Ok(root);
        }
        let Witnesses {
            mut groups,
            mut leaves,
        } = witnesses.into_inner();
        let mut touched_leaves = BTreeSet::new();
        let mut touched_groups = BTreeSet::new();
        // The same reader authenticated each old row before computing its delta.
        for patch in patches {
            let leaf = leaf_key(patch.id);
            let data = leaves
                .get_mut(&leaf)
                .ok_or("Unverified navigation patch leaf")?;
            let index = entry_offset(data, patch.id).ok_or("Unverified navigation patch row")?;
            let next = row_digest(
                patch.id,
                patch.parent,
                patch.name,
                seal.sortable_allocation(patch.rollup.allocated),
                &seal.rollup(patch.id, patch.parent, patch.name, patch.rollup),
            );
            data[index..index + DIGEST].copy_from_slice(&next);
            touched_leaves.insert(leaf);
            touched_groups.insert(leaf / FANOUT);
        }
        let mut write = connection
            .prepare_cached("UPDATE nav_membership SET data=?2 WHERE id=?1")
            .map_err(|error| error.to_string())?;
        let mut update = |key, data: &[u8]| {
            if write
                .execute(params![key, data])
                .map_err(|error| error.to_string())?
                != 1
            {
                return Err("Missing navigation membership witness during patch".into());
            }
            Ok::<_, String>(())
        };
        for leaf in touched_leaves {
            let data = &leaves[&leaf];
            let directory = groups
                .get_mut(&(leaf / FANOUT))
                .ok_or("Unverified navigation patch group")?;
            directory[slot(leaf % FANOUT)].copy_from_slice(&page_digest(leaf, data));
            update(leaf, data)?;
        }
        for group in touched_groups {
            let directory = &groups[&group];
            let key = group_key(group);
            root[slot(group)].copy_from_slice(&page_digest(key, directory));
            update(key, directory)?;
        }
        Ok(root)
    }
}

pub(super) fn rebuild(
    connection: &Connection,
    seal: &NavSeal,
    navigation: &[NavDraft<'_>],
) -> Result<Root, String> {
    let mut leaves = vec![Vec::new(); LEAVES];
    for row in navigation {
        let leaf = &mut leaves[leaf_key(row.id)];
        if leaf.len() == MAX_LEAF {
            return Err("Navigation membership leaf exceeds its allowance".into());
        }
        // Navigation is sorted by ID, so every leaf is also sorted.
        leaf.extend_from_slice(&row.id.to_le_bytes());
        leaf.extend_from_slice(&row_digest(
            row.id,
            row.parent,
            row.name,
            seal.sortable_allocation(row.rollup.allocated),
            &seal.rollup(row.id, row.parent, row.name, row.rollup),
        ));
    }
    let mut groups = [[0; DIRECTORY]; FANOUT];
    for (leaf, data) in leaves
        .iter()
        .enumerate()
        .filter(|(_, data)| !data.is_empty())
    {
        groups[leaf / FANOUT][slot(leaf % FANOUT)].copy_from_slice(&page_digest(leaf, data));
    }
    let mut root = [0; DIRECTORY];
    for (group, data) in groups
        .iter()
        .enumerate()
        .filter(|(_, data)| data.iter().any(|byte| *byte != 0))
    {
        root[slot(group)].copy_from_slice(&page_digest(group_key(group), data));
    }
    let mut upsert = connection
        .prepare_cached("INSERT INTO nav_membership VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET data=excluded.data WHERE nav_membership.data<>excluded.data")
        .map_err(|error| error.to_string())?;
    let mut delete = connection
        .prepare_cached("DELETE FROM nav_membership WHERE id=?1")
        .map_err(|error| error.to_string())?;
    {
        // The index domain itself has a small fixed cardinality. Prune witnesses
        // for removed IDs without rewriting already identical proof rows.
        let mut statement = connection
            .prepare_cached("SELECT id FROM nav_membership ORDER BY id")
            .map_err(|error| error.to_string())?;
        let old = statement
            .query_map([], |row| row.get::<_, i64>(0))
            .map_err(|error| error.to_string())?;
        let removed = old
            .filter_map(|key| match key {
                Ok(key)
                    if (0..(LEAVES as i64)).contains(&key) && !leaves[key as usize].is_empty() =>
                {
                    None
                }
                Ok(key)
                    if ((LEAVES as i64)..((LEAVES + FANOUT) as i64)).contains(&key)
                        && root[slot(key as usize - LEAVES)] != EMPTY =>
                {
                    None
                }
                result => Some(result),
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;
        for key in removed {
            delete
                .execute(params![key])
                .map_err(|error| error.to_string())?;
        }
    }
    for (leaf, data) in leaves
        .iter()
        .enumerate()
        .filter(|(_, data)| !data.is_empty())
    {
        upsert
            .execute(params![leaf, data])
            .map_err(|error| error.to_string())?;
    }
    for (group, data) in groups
        .iter()
        .enumerate()
        .filter(|(group, _)| root[slot(*group)] != EMPTY)
    {
        upsert
            .execute(params![group_key(group), data.as_slice()])
            .map_err(|error| error.to_string())?;
    }
    Ok(root)
}
