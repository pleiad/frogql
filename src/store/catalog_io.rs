//! Persistence for the graph-type catalog.
//!
//! The catalog is serialized as JSON and stored in a chain of pages with
//! `PageType::Catalog`. The `.gdb` header points at the chain root via
//! `header.catalog_root`. Format on each page (after the standard 8-byte
//! page header at byte 0):
//!
//! ```text
//! first page:        [next_page u32 LE] [total_len u32 LE] [payload..]
//! continuation pages: [next_page u32 LE]                    [payload..]
//! ```
//!
//! `next_page = 0` marks the end of the chain. `total_len` lets the
//! reader stop before trailing zero bytes in the last page even when the
//! chain is reused for a longer payload later.
//!
//! Allocation strategy: each `write_catalog` call frees the old chain
//! (if any) and writes a fresh one. This keeps reads cheap (no read of
//! a free chain to track in-use pages) at the cost of churn in the page
//! free list. Catalogs are small (single-page in practice), so the
//! tradeoff is fine.

use std::io;

use crate::pager::{Page, PageType, Pager, PAGE_SIZE};
use crate::runtime::catalog::GraphTypeCatalog;

const PAGE_HEADER: usize = 8;
const NEXT_PTR: usize = 4;
const TOTAL_LEN: usize = 4;
const FIRST_HEADER_END: usize = PAGE_HEADER + NEXT_PTR + TOTAL_LEN; // 16
const CONT_HEADER_END: usize = PAGE_HEADER + NEXT_PTR; // 12

const PAYLOAD_FIRST: usize = PAGE_SIZE - FIRST_HEADER_END; // 4080
const PAYLOAD_CONT: usize = PAGE_SIZE - CONT_HEADER_END; // 4084

/// Read and deserialize a catalog from the chain rooted at `root`.
/// `root == 0` returns an empty catalog (used for legacy `.gdb` files
/// and freshly-created databases).
pub fn read_catalog(pager: &mut Pager, root: u32) -> io::Result<GraphTypeCatalog> {
    if root == 0 {
        return Ok(GraphTypeCatalog::new());
    }
    let bytes = read_chain(pager, root)?;
    if bytes.is_empty() {
        return Ok(GraphTypeCatalog::new());
    }
    match serde_json::from_slice(&bytes) {
        Ok(cat) => Ok(cat),
        Err(e) if e.to_string().starts_with("recursion limit exceeded") => {
            recover_over_nested(&bytes)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("catalog: {e}")))
        }
        Err(e) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("catalog: {e}"),
        )),
    }
}

/// Stack the recovery thread reserves per byte of catalog JSON. The
/// over-nested shape costs two JSON levels per ~16 bytes, and parsing a
/// level into a `serde_json::Value` takes well under the ~4 KiB this
/// allows even in a debug build. It is address space, not memory: pages
/// are touched only as deep as the parse goes.
const RECOVERY_STACK_PER_BYTE: u64 = 512;
const RECOVERY_STACK_MIN: u64 = 64 << 20;
const RECOVERY_STACK_MAX: u64 = 4 << 30;
/// serde_json's own default, which `from_value` below does not enforce.
const MAX_DEPTH_AFTER_REPAIR: usize = 128;

/// Read back a catalog that releases v0.5.0-v0.6.0 wrote nested past
/// serde_json's recursion limit, and repair it on the way in.
///
/// Those releases' schema inference added one union level per node for a
/// property with mixed types (`SimpleType::union` did not absorb a member
/// it already held), so LDBC's `Tag.name` became a union 20 758 levels
/// deep and the file could not be reopened. The JSON is parsed without
/// the limit on a thread whose stack fits it, each binary `Union` spine is
/// flattened and de-duplicated (union is associative, commutative and
/// idempotent, so the type is unchanged), and the now-shallow value is
/// decoded as usual. The next `save` writes the repaired form.
///
/// `None` when the bytes do not parse even without the limit, or the
/// repair leaves something deeper than the limit: the caller reports the
/// original error.
fn recover_over_nested(bytes: &[u8]) -> Option<GraphTypeCatalog> {
    use serde::Deserialize;

    let want = (bytes.len() as u64)
        .saturating_mul(RECOVERY_STACK_PER_BYTE)
        .clamp(RECOVERY_STACK_MIN, RECOVERY_STACK_MAX);
    let stack = usize::try_from(want).ok()?;
    let owned = bytes.to_vec();
    // The deep value is parsed, dismantled and dropped on this thread;
    // only the repaired, shallow one crosses back. (`GraphTypeCatalog`
    // holds `Rc`s, so it could not cross anyway.)
    let repaired = std::thread::Builder::new()
        .name("catalog-recovery".into())
        .stack_size(stack)
        .spawn(move || {
            let mut de = serde_json::Deserializer::from_slice(&owned);
            de.disable_recursion_limit();
            let mut v = serde_json::Value::deserialize(&mut de).ok()?;
            de.end().ok()?;
            flatten_unions(&mut v);
            Some(v)
        })
        .ok()?
        .join()
        .ok()??;
    if json_depth(&repaired) > MAX_DEPTH_AFTER_REPAIR {
        return None;
    }
    if std::env::var_os("FROGQL_TRACE_OPEN").is_some() {
        eprintln!(
            "  catalog: repaired a {} KiB catalog nested past the parser's limit \
             (written by v0.5.0-v0.6.0); `save` stores the repaired form",
            bytes.len() / 1024
        );
    }
    serde_json::from_value(repaired).ok()
}

/// `{"Union": [a, b]}`, the serde encoding of `SimpleType::Union` and
/// `VariableType::Union`, both binary joins.
fn union_pair(v: &mut serde_json::Value) -> Option<&mut Vec<serde_json::Value>> {
    match v {
        serde_json::Value::Object(m) if m.len() == 1 => match m.get_mut("Union") {
            Some(serde_json::Value::Array(a)) if a.len() == 2 => Some(a),
            _ => None,
        },
        _ => None,
    }
}

/// Rewrite every union spine as a left-nested union of its distinct
/// members, in first-occurrence order. The spine is taken apart with an
/// explicit stack, so neither the walk nor the drop of the old spine
/// recurses through it.
fn flatten_unions(v: &mut serde_json::Value) {
    if union_pair(v).is_some() {
        let mut members: Vec<serde_json::Value> = Vec::new();
        let mut work = vec![std::mem::take(v)];
        while let Some(mut node) = work.pop() {
            if let Some(pair) = union_pair(&mut node) {
                let (b, a) = (pair.pop(), pair.pop());
                work.extend(b);
                work.extend(a); // popped first: left before right
            } else {
                flatten_unions(&mut node);
                if !members.contains(&node) {
                    members.push(node);
                }
            }
        }
        let mut it = members.into_iter();
        if let Some(first) = it.next() {
            *v = it.fold(first, |acc, m| {
                let mut o = serde_json::Map::new();
                o.insert("Union".into(), serde_json::Value::Array(vec![acc, m]));
                serde_json::Value::Object(o)
            });
        }
        return;
    }
    match v {
        serde_json::Value::Array(a) => a.iter_mut().for_each(flatten_unions),
        serde_json::Value::Object(m) => m.values_mut().for_each(flatten_unions),
        _ => {}
    }
}

/// Nesting depth of a JSON value, without recursion.
fn json_depth(v: &serde_json::Value) -> usize {
    let mut max = 0;
    let mut work = vec![(v, 1usize)];
    while let Some((node, d)) = work.pop() {
        max = max.max(d);
        match node {
            serde_json::Value::Array(a) => work.extend(a.iter().map(|c| (c, d + 1))),
            serde_json::Value::Object(m) => work.extend(m.values().map(|c| (c, d + 1))),
            _ => {}
        }
    }
    max
}

/// Serialize and write `catalog` to a new chain. Frees the old chain
/// rooted at `old_root` (if non-zero) before allocating new pages, so
/// page numbers can be reused. Returns the new root page.
pub fn write_catalog(
    pager: &mut Pager,
    catalog: &GraphTypeCatalog,
    old_root: u32,
) -> io::Result<u32> {
    if old_root != 0 {
        free_chain(pager, old_root)?;
    }
    let json = serde_json::to_vec(catalog)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("catalog encode: {e}")))?;
    write_chain(pager, &json)
}

/// Walk a catalog chain and free every page. Used both before a write
/// (to reclaim pages) and on `DROP`-everything paths.
pub fn free_chain(pager: &mut Pager, root: u32) -> io::Result<()> {
    let mut p = root;
    while p != 0 {
        let page = pager.read_page(p)?;
        let next = read_next_pointer(&page);
        pager.free_page(p)?;
        p = next;
    }
    Ok(())
}

fn read_chain(pager: &mut Pager, root: u32) -> io::Result<Vec<u8>> {
    let first = pager.read_page(root)?;
    if first.page_type() != PageType::Catalog {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "catalog root page {root} has type {:?}, expected Catalog",
                first.page_type()
            ),
        ));
    }
    let total = u32::from_le_bytes([
        first.data[12],
        first.data[13],
        first.data[14],
        first.data[15],
    ]) as usize;
    let mut out = Vec::with_capacity(total);
    let chunk_first = total.min(PAYLOAD_FIRST);
    out.extend_from_slice(&first.data[FIRST_HEADER_END..FIRST_HEADER_END + chunk_first]);

    let mut next = read_next_pointer(&first);
    while next != 0 && out.len() < total {
        let page = pager.read_page(next)?;
        let chunk = (total - out.len()).min(PAYLOAD_CONT);
        out.extend_from_slice(&page.data[CONT_HEADER_END..CONT_HEADER_END + chunk]);
        next = read_next_pointer(&page);
    }

    Ok(out)
}

fn write_chain(pager: &mut Pager, payload: &[u8]) -> io::Result<u32> {
    let total = payload.len();
    let pages_needed = if total <= PAYLOAD_FIRST {
        1
    } else {
        // div-ceil open-coded to keep MSRV at 1.71 (`div_ceil` is 1.73).
        1 + (total - PAYLOAD_FIRST + PAYLOAD_CONT - 1) / PAYLOAD_CONT
    };

    let mut nums: Vec<u32> = Vec::with_capacity(pages_needed);
    for _ in 0..pages_needed {
        nums.push(pager.allocate_page()?);
    }

    let mut offset = 0;
    for (i, &pg_num) in nums.iter().enumerate() {
        let cap = if i == 0 { PAYLOAD_FIRST } else { PAYLOAD_CONT };
        let end = (offset + cap).min(total);
        let chunk = &payload[offset..end];
        let next = if i + 1 < nums.len() { nums[i + 1] } else { 0 };

        let mut page = Page::new(PageType::Catalog);
        page.data[PAGE_HEADER..PAGE_HEADER + 4].copy_from_slice(&next.to_le_bytes());
        let mut data_start = PAGE_HEADER + NEXT_PTR;
        if i == 0 {
            page.data[data_start..data_start + 4].copy_from_slice(&(total as u32).to_le_bytes());
            data_start += TOTAL_LEN;
        }
        page.data[data_start..data_start + chunk.len()].copy_from_slice(chunk);
        pager.write_page(pg_num, &page)?;

        offset = end;
    }

    Ok(nums[0])
}

fn read_next_pointer(page: &Page) -> u32 {
    u32::from_le_bytes([
        page.data[PAGE_HEADER],
        page.data[PAGE_HEADER + 1],
        page.data[PAGE_HEADER + 2],
        page.data[PAGE_HEADER + 3],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::catalog::GraphTypeCatalog;
    use crate::typing::variable_type::Schema;
    use std::path::PathBuf;

    fn temp_db(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("gqlrust_catalog_io_test");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        let _ = std::fs::remove_file(&p);
        p
    }

    #[test]
    fn roundtrip_empty_catalog() {
        let path = temp_db("empty.gdb");
        let mut pager = Pager::create(&path).unwrap();
        let cat = GraphTypeCatalog::new();
        let root = write_catalog(&mut pager, &cat, 0).unwrap();
        assert!(root != 0);
        let back = read_catalog(&mut pager, root).unwrap();
        assert!(back.types.is_empty());
        assert!(back.active_name().is_none());
    }

    #[test]
    fn roundtrip_default_catalog() {
        let path = temp_db("default.gdb");
        let mut pager = Pager::create(&path).unwrap();
        let mut cat = GraphTypeCatalog::new();
        cat.install_default(Schema::star());
        let root = write_catalog(&mut pager, &cat, 0).unwrap();
        let back = read_catalog(&mut pager, root).unwrap();
        assert_eq!(back.active_name(), Some("DEFAULT"));
        assert!(back.contains("DEFAULT"));
    }

    #[test]
    fn read_zero_root_is_empty() {
        let path = temp_db("zeroroot.gdb");
        let mut pager = Pager::create(&path).unwrap();
        let back = read_catalog(&mut pager, 0).unwrap();
        assert!(back.types.is_empty());
        assert!(back.active_name().is_none());
    }

    #[test]
    fn rewrite_frees_old_chain() {
        let path = temp_db("rewrite.gdb");
        let mut pager = Pager::create(&path).unwrap();
        let mut cat = GraphTypeCatalog::new();
        cat.install_default(Schema::star());
        let root1 = write_catalog(&mut pager, &cat, 0).unwrap();
        let root2 = write_catalog(&mut pager, &cat, root1).unwrap();
        // The freed page should have been recycled into the new chain,
        // so root2 reuses root1.
        assert_eq!(root1, root2);
    }

    use crate::typing::descriptor_type::DescriptorType;
    use crate::typing::label_type::LabelType;
    use crate::typing::property_type::PropertyType;
    use crate::typing::simple_type::SimpleType;
    use crate::typing::variable_type::VariableType;

    /// `Tag.name`, typed `str` on most tags and `int` on one.
    fn mixed_name_type() -> SimpleType {
        SimpleType::union(&SimpleType::S, &SimpleType::Z)
    }

    /// The catalog JSON releases v0.5.0-v0.6.0 wrote for such a property:
    /// the union one level deeper per tag, `depth` levels in all.
    fn over_nested_catalog_json(depth: usize) -> String {
        let mut props = std::collections::BTreeMap::new();
        props.insert("name".to_string(), mixed_name_type());
        let tag = VariableType::Node(DescriptorType::new(
            LabelType::Label("Tag".into()),
            PropertyType::Closed(props),
        ));
        let mut cat = GraphTypeCatalog::new();
        cat.install_default(Schema::from_parts(vec![tag], vec![]));
        let shallow = serde_json::to_string(&cat).unwrap();
        let core = r#"{"Union":["S","Z"]}"#;
        assert!(shallow.contains(core), "encoding changed: {shallow}");
        let deep = format!(
            "{}{core}{}",
            r#"{"Union":["#.repeat(depth),
            r#","S"]}"#.repeat(depth)
        );
        shallow.replacen(core, &deep, 1)
    }

    fn default_name_type(cat: &GraphTypeCatalog) -> SimpleType {
        let schema = cat.active_schema();
        match &schema.nodes[0] {
            VariableType::Node(d) => match &d.props {
                PropertyType::Closed(m) => m["name"].clone(),
                other => panic!("expected a closed record, got {other:?}"),
            },
            other => panic!("expected a node type, got {other:?}"),
        }
    }

    /// A catalog nested past serde_json's limit reads back, with the
    /// union flattened to its two distinct members.
    #[test]
    fn reads_back_a_catalog_nested_past_the_parser_limit() {
        let json = over_nested_catalog_json(20_000);
        assert!(
            serde_json::from_str::<GraphTypeCatalog>(&json).is_err(),
            "the fixture must be too deep for the plain reader"
        );
        let path = temp_db("over_nested.gdb");
        let mut pager = Pager::create(&path).unwrap();
        let root = write_chain(&mut pager, json.as_bytes()).unwrap();
        let back = read_catalog(&mut pager, root).unwrap();
        assert_eq!(back.active_name(), Some("DEFAULT"));
        assert_eq!(default_name_type(&back), mixed_name_type());
    }

    /// A catalog that is malformed, not merely deep, is still an error.
    #[test]
    fn a_malformed_catalog_is_still_an_error() {
        let json = over_nested_catalog_json(200);
        let broken = &json[..json.len() - 3];
        let path = temp_db("over_nested_broken.gdb");
        let mut pager = Pager::create(&path).unwrap();
        let root = write_chain(&mut pager, broken.as_bytes()).unwrap();
        let err = match read_catalog(&mut pager, root) {
            Ok(_) => panic!("a truncated catalog must not read back"),
            Err(e) => e,
        };
        assert!(err.to_string().starts_with("catalog:"), "{err}");
    }

    /// End to end: a database whose catalog a v0.5.x release over-nested
    /// opens, and `save` writes a catalog the plain reader accepts.
    #[test]
    fn a_database_with_an_over_nested_catalog_opens_and_saves_repaired() {
        use crate::model::graph::MemoryGraphStore;
        use crate::store::lazy::LazyGraphStore;

        let path = temp_db("over_nested_db.gdb");
        let g = MemoryGraphStore::from_json_str(
            r#"{"nodes": [
                {"id": "a", "labels": ["Tag"], "props": {"name": "x"}},
                {"id": "b", "labels": ["Tag"], "props": {"name": 1984}}
            ], "edges": []}"#,
        )
        .unwrap();
        crate::store::io::save_graph(&g, &path).unwrap();
        {
            let mut pager = Pager::open(&path).unwrap();
            let json = over_nested_catalog_json(20_000);
            let root = write_chain(&mut pager, json.as_bytes()).unwrap();
            pager.header.catalog_root = root;
            pager.header.active_type_name = Some("DEFAULT".into());
            pager.write_header().unwrap();
        }

        let store = LazyGraphStore::open(&path).expect("over-nested catalog must open");
        assert_eq!(default_name_type(&store.catalog()), mixed_name_type());
        store.save(&path).unwrap();
        drop(store);

        let mut pager = Pager::open(&path).unwrap();
        let root = pager.header.catalog_root;
        let bytes = read_chain(&mut pager, root).unwrap();
        serde_json::from_slice::<GraphTypeCatalog>(&bytes)
            .expect("the saved catalog must not need the repair");
    }
}
