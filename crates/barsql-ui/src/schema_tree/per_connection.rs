use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::schema_objects::{Group, ObjectRow, group_key, schema_group_key};

pub(super) enum GroupState {
    // By the load's number, so a result lands only while its group still waits for that load.
    Loading(u64),
    Loaded(Vec<ObjectRow>),
    // Kept so a search doesn't ask again, while opening the group does.
    Failed,
}

// A table's object group, or a schema's functions or procedures without `table`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct GroupKey {
    pub schema: String,
    pub table: Option<String>,
    pub group: Group,
}

impl GroupKey {
    pub fn table(schema: &str, table: &str, group: Group) -> Self {
        Self { schema: schema.to_string(), table: Some(table.to_string()), group }
    }

    pub fn schema(schema: &str, group: Group) -> Self {
        Self { schema: schema.to_string(), table: None, group }
    }

    // The part of row ids that names the group.
    pub fn row_key(&self, connection_id: &str) -> String {
        match &self.table {
            Some(table) => group_key(connection_id, &self.schema, table, self.group),
            None => schema_group_key(connection_id, &self.schema, self.group),
        }
    }

    // The groups one catalog read fills.
    pub fn loaded_with(&self) -> Vec<GroupKey> {
        match &self.table {
            Some(_) => vec![self.clone()],
            None => Group::SCHEMA.map(|group| Self { group, ..self.clone() }).to_vec(),
        }
    }
}

// One connection's open rows and loaded object groups.
#[derive(Default)]
pub(super) struct ConnectionTree {
    schemas: BTreeSet<String>,
    tables: BTreeMap<String, BTreeSet<String>>,
    pub groups: HashMap<GroupKey, GroupState>,
    pub open_groups: HashSet<GroupKey>,
    pub loads: u64,
    // The schema generation the groups were loaded under.
    pub generation: Option<u64>,
    // The cache's count of DDL runs the open groups have followed.
    pub ddl_runs: Option<u64>,
}

impl ConnectionTree {
    pub fn schema_open(&self, schema: &str) -> bool {
        self.schemas.contains(schema)
    }

    pub fn table_open(&self, schema: &str, table: &str) -> bool {
        self.tables.get(schema).is_some_and(|tables| tables.contains(table))
    }

    pub fn open_schema(&mut self, schema: &str) {
        self.schemas.insert(schema.to_string());
    }

    // Returns whether it was open.
    pub fn close_schema(&mut self, schema: &str) -> bool {
        self.schemas.remove(schema)
    }

    pub fn open_table(&mut self, schema: &str, table: &str) {
        self.tables.entry(schema.to_string()).or_default().insert(table.to_string());
    }

    // Returns whether it was open.
    pub fn close_table(&mut self, schema: &str, table: &str) -> bool {
        let Some(tables) = self.tables.get_mut(schema) else { return false };
        let was = tables.remove(table);
        if tables.is_empty() {
            self.tables.remove(schema);
        }
        was
    }

    pub fn forget_groups(&mut self) {
        self.groups.clear();
        self.open_groups.clear();
    }

    pub fn forget_schema_groups(&mut self, schema: &str) {
        self.groups.retain(|key, _| key.schema != schema);
        self.open_groups.retain(|key| key.schema != schema);
    }

    pub fn collapse(&mut self) {
        self.schemas.clear();
        self.tables.clear();
        self.open_groups.clear();
    }

    // Whether a row under any schema `shown` keeps is open.
    pub fn any_open(&self, shown: impl Fn(&str) -> bool) -> bool {
        self.schemas.iter().any(|schema| shown(schema))
            || self.tables.keys().any(|schema| shown(schema))
            || self.open_groups.iter().any(|key| shown(&key.schema))
    }
}

// Every connection's tree, by connection id.
#[derive(Default)]
pub(super) struct Trees(HashMap<String, ConnectionTree>);

impl Trees {
    // From the saved `connection:schema` and `connection:schema:table` maps. A table key whose names hold a `:`
    // splits more than one way, so each split is kept, as each used to match the saved key.
    pub fn from_saved(schemas: BTreeMap<String, bool>, tables: BTreeMap<String, bool>) -> Self {
        let mut trees = Self::default();
        for key in schemas.into_iter().filter(|(_, open)| *open).map(|(key, _)| key) {
            if let Some((id, schema)) = key.split_once(':') {
                trees.entry(id).open_schema(schema);
            }
        }
        for key in tables.into_iter().filter(|(_, open)| *open).map(|(key, _)| key) {
            let Some((id, rest)) = key.split_once(':') else { continue };
            let tree = trees.entry(id);
            for (at, _) in rest.match_indices(':') {
                tree.open_table(&rest[..at], &rest[at + 1..]);
            }
        }
        trees
    }

    pub fn saved_schemas(&self) -> BTreeMap<String, bool> {
        let rows = self.0.iter().flat_map(|(id, tree)| tree.schemas.iter().map(move |schema| format!("{id}:{schema}")));
        rows.map(|key| (key, true)).collect()
    }

    pub fn saved_tables(&self) -> BTreeMap<String, bool> {
        let rows = self.0.iter().flat_map(|(id, tree)| {
            tree.tables
                .iter()
                .flat_map(move |(schema, tables)| tables.iter().map(move |t| format!("{id}:{schema}:{t}")))
        });
        rows.map(|key| (key, true)).collect()
    }

    pub fn get(&self, connection_id: &str) -> Option<&ConnectionTree> {
        self.0.get(connection_id)
    }

    pub fn get_mut(&mut self, connection_id: &str) -> Option<&mut ConnectionTree> {
        self.0.get_mut(connection_id)
    }

    pub fn entry(&mut self, connection_id: &str) -> &mut ConnectionTree {
        self.0.entry(connection_id.to_string()).or_default()
    }

    pub fn forget_all_groups(&mut self) {
        self.0.values_mut().for_each(ConnectionTree::forget_groups);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(keys: &[&str]) -> BTreeMap<String, bool> {
        keys.iter().map(|key| (key.to_string(), true)).collect()
    }

    #[test]
    fn saved_rows_read_back_and_save_as_they_were() {
        let schemas = saved(&["c1:main", "c1:odd:name", "c2:public"]);
        let tables = saved(&["c1:main:users", "c1:a:b:c", "c2:public:orders"]);
        let mut with_closed = tables.clone();
        with_closed.insert("c1:main:gone".into(), false);
        let trees = Trees::from_saved(schemas.clone(), with_closed);
        let c1 = trees.get("c1").unwrap();
        assert!(c1.schema_open("main") && c1.schema_open("odd:name") && !c1.schema_open("public"));
        assert!(c1.table_open("main", "users") && !c1.table_open("main", "gone"));
        assert!(c1.table_open("a", "b:c") && c1.table_open("a:b", "c"), "either split of a name with a colon");
        assert!(trees.get("c2").unwrap().table_open("public", "orders"));
        assert_eq!(trees.saved_schemas(), schemas);
        assert_eq!(trees.saved_tables(), tables);
    }

    #[test]
    fn names_with_colons_stay_apart() {
        let mut tree = ConnectionTree::default();
        tree.open_schema("a:b");
        tree.open_table("a", "b:c");
        tree.groups.insert(GroupKey::table("a:b", "t", Group::Indexes), GroupState::Loading(0));
        tree.groups.insert(GroupKey::schema("a", Group::Functions), GroupState::Loading(0));
        assert!(!tree.schema_open("a"));
        assert!(!tree.table_open("a:b", "c"));
        tree.forget_schema_groups("a");
        assert_eq!(tree.groups.keys().map(|key| key.schema.as_str()).collect::<Vec<_>>(), ["a:b"]);
        assert_eq!(GroupKey::schema("a", Group::Procedures).row_key("c1"), "c1:a:procedures");
        assert_eq!(GroupKey::table("a", "t", Group::Indexes).row_key("c1"), "c1:a:t:indexes");
    }

    #[test]
    fn a_schemas_functions_and_procedures_load_together() {
        let functions = GroupKey::schema("s", Group::Functions);
        let both = [functions.clone(), GroupKey::schema("s", Group::Procedures)];
        assert_eq!(functions.loaded_with(), both);
        assert_eq!(both[1].loaded_with(), both);
        let indexes = GroupKey::table("s", "t", Group::Indexes);
        assert_eq!(indexes.loaded_with(), std::slice::from_ref(&indexes));
    }
}
