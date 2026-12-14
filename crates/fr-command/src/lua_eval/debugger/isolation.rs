//! SCRIPT DEBUG YES must isolate the interpreter as well as the keyspace.
//!
//! The string metatable is a mutable, cross-EVAL root. Replacing its top-level
//! fields is insufficient: existing closures share upvalue cells and function
//! environments, and existing coroutines retain mutable continuation state.
//! Checkpoint those objects in place so their identities and aliases survive.
//! The caller restores this guard before the eval-end cycle collection.

use super::super::{
    CJSON_CONFIG, CjsonConfig, LUA_STRING_METATABLE, LuaCell, LuaCoroutine, LuaCoroutineInner,
    LuaGraphEdge, LuaHashKey, LuaMap, LuaSet, LuaTable, LuaUserdata, LuaValue,
    bump_lua_field_epoch, cjson_config, lua_string_metatable,
};
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

type FunctionEnvironment = Rc<RefCell<Option<LuaTable>>>;

/// Store the table's contents separately from LuaTableInner: cloning an inner
/// directly would also clone its allocation/drop accounting identity.
struct TableSnapshot {
    table: LuaTable,
    array: Vec<LuaValue>,
    string_hash: LuaMap<Vec<u8>, LuaValue>,
    string_keys_order: Vec<Vec<u8>>,
    other_hash: Vec<(LuaValue, LuaValue)>,
    other_keys: Option<Box<LuaSet<LuaHashKey>>>,
    metatable: Option<LuaTable>,
    readonly: bool,
}

impl TableSnapshot {
    fn capture(table: &LuaTable, pending: &mut Vec<LuaGraphEdge>) -> Self {
        let inner = table.inner.borrow();
        pending.extend(inner.array.iter().cloned().map(LuaGraphEdge::Value));
        pending.extend(inner.string_hash.values().cloned().map(LuaGraphEdge::Value));
        for (key, value) in &inner.other_hash {
            pending.push(LuaGraphEdge::Value(key.clone()));
            pending.push(LuaGraphEdge::Value(value.clone()));
        }
        if let Some(metatable) = &inner.metatable {
            pending.push(LuaGraphEdge::Value(LuaValue::Table(metatable.clone())));
        }
        Self {
            table: table.clone(),
            array: inner.array.clone(),
            string_hash: inner.string_hash.clone(),
            string_keys_order: inner.string_keys_order.clone(),
            other_hash: inner.other_hash.clone(),
            other_keys: inner.other_keys.clone(),
            metatable: inner.metatable.clone(),
            readonly: inner.readonly,
        }
    }

    fn restore(&mut self) {
        let mut inner = self.table.inner.borrow_mut();
        // Retain the displaced graph until every original node is restored.
        // The outer LuaGcScope then breaks any debugger-only cycles.
        std::mem::swap(&mut inner.array, &mut self.array);
        std::mem::swap(&mut inner.string_hash, &mut self.string_hash);
        std::mem::swap(&mut inner.string_keys_order, &mut self.string_keys_order);
        std::mem::swap(&mut inner.other_hash, &mut self.other_hash);
        std::mem::swap(&mut inner.other_keys, &mut self.other_keys);
        std::mem::swap(&mut inner.metatable, &mut self.metatable);
        inner.readonly = self.readonly;
    }
}

pub(crate) struct IsolationScope {
    config: CjsonConfig,
    string_metatable: LuaTable,
    tables: Vec<TableSnapshot>,
    cells: Vec<(LuaCell, LuaValue)>,
    function_environments: Vec<(FunctionEnvironment, Option<LuaTable>)>,
    coroutines: Vec<(LuaCoroutine, LuaCoroutineInner)>,
}

impl IsolationScope {
    pub(crate) fn enter() -> Self {
        // Initialize the otherwise lazy root before checkpointing. It uses
        // shared-template allocation, so an unregistered new root must never
        // be left holding a debugger-created self-reference after this scope.
        let string_metatable = lua_string_metatable();
        let mut snapshot = Self {
            config: cjson_config(),
            string_metatable: string_metatable.clone(),
            tables: Vec::new(),
            cells: Vec::new(),
            function_environments: Vec::new(),
            coroutines: Vec::new(),
        };
        let mut seen_tables = HashSet::new();
        let mut seen_cells = HashSet::new();
        let mut seen_environments = HashSet::new();
        let mut seen_coroutines = HashSet::new();
        let mut pending = vec![LuaGraphEdge::Value(LuaValue::Table(string_metatable))];
        while let Some(edge) = pending.pop() {
            match edge {
                LuaGraphEdge::Cell(cell) => {
                    if seen_cells.insert(Rc::as_ptr(&cell) as usize) {
                        let value = cell.borrow().clone();
                        pending.push(LuaGraphEdge::Value(value.clone()));
                        snapshot.cells.push((cell, value));
                    }
                }
                LuaGraphEdge::Value(value) => match value {
                    LuaValue::Table(table) => {
                        if !seen_tables.insert(Rc::as_ptr(&table.inner) as usize) {
                            continue;
                        }
                        // The standard-library templates are recursively
                        // protected. The string metatable itself is not.
                        let immutable_template = {
                            let inner = table.inner.borrow();
                            inner.shared_template && inner.readonly
                        };
                        if !immutable_template {
                            snapshot
                                .tables
                                .push(TableSnapshot::capture(&table, &mut pending));
                        }
                    }
                    LuaValue::Function(function) => {
                        if let Some(captured) = &function.captured_env {
                            for scope in captured {
                                pending.extend(
                                    scope
                                        .iter()
                                        .map(|(_, cell)| LuaGraphEdge::Cell(cell.clone())),
                                );
                            }
                        }
                        let environment = &function.env_table;
                        if seen_environments.insert(Rc::as_ptr(environment) as usize) {
                            let table = environment.borrow().clone();
                            if let Some(table) = &table {
                                pending.push(LuaGraphEdge::Value(LuaValue::Table(table.clone())));
                            }
                            snapshot
                                .function_environments
                                .push((environment.clone(), table));
                        }
                    }
                    LuaValue::Coroutine(coroutine) | LuaValue::WrappedCoroutine(coroutine) => {
                        if seen_coroutines.insert(Rc::as_ptr(&coroutine.inner) as usize) {
                            let inner = coroutine.inner.borrow().clone();
                            inner.retained_edges(&mut pending);
                            snapshot.coroutines.push((coroutine, inner));
                        }
                    }
                    LuaValue::Userdata(LuaUserdata::Proxy(proxy)) => {
                        if let Some(table) = proxy.metatable {
                            pending.push(LuaGraphEdge::Value(LuaValue::Table(table)));
                        }
                    }
                    LuaValue::Nil
                    | LuaValue::Bool(_)
                    | LuaValue::Number(_)
                    | LuaValue::Str(_)
                    | LuaValue::RustFunction(_)
                    | LuaValue::Userdata(LuaUserdata::CjsonNull) => {}
                },
            }
        }
        snapshot
    }
}

impl Drop for IsolationScope {
    fn drop(&mut self) {
        CJSON_CONFIG.set(self.config);
        for table in &mut self.tables {
            table.restore();
        }
        for (cell, value) in &mut self.cells {
            std::mem::swap(&mut *cell.borrow_mut(), value);
        }
        for (environment, table) in &mut self.function_environments {
            std::mem::swap(&mut *environment.borrow_mut(), table);
        }
        for (coroutine, inner) in &mut self.coroutines {
            std::mem::swap(&mut *coroutine.inner.borrow_mut(), inner);
        }
        LUA_STRING_METATABLE.set(Some(self.string_metatable.clone()));
        // Bump site 6 of 6 (see LUA_TABLE_FIELD_EPOCH).
        bump_lua_field_epoch();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lua_eval::{LuaGcScope, LuaState, lua_to_resp};
    use fr_protocol::RespFrame;
    use fr_store::Store;

    // Keep collection under the test's outer guard so fixtures retained across
    // these fresh VMs can be reclaimed after restoring the original root.
    fn run(source: &[u8], store: &mut Store) -> Result<RespFrame, String> {
        let mut state = LuaState::new(store, 0);
        let result = state.execute(source)?;
        Ok(lua_to_resp(&result, false))
    }

    #[test]
    fn isolated_shared_graph_restores_aliases_upvalues_environments_and_userdata() {
        let _gc = LuaGcScope::enter();
        let _restore = IsolationScope::enter();
        let mut store = Store::new();
        run(
            br#"
local mt = getmetatable('')
local n = 10
local t = {value = 10}
t.self = t
local function counter(d) n = n + d; t.value = t.value + d; return n end
local function envfn() return marker end
setfenv(envfn, {marker = 'parent'})
local proxy = newproxy(true)
getmetatable(proxy).value = 3
mt.__fr_isolation = {t = t, alias = t, counter = counter, envfn = envfn, proxy = proxy, root = mt}
cjson.encode_number_precision(11)
return 1
"#,
            &mut store,
        )
        .unwrap();
        let check = br#"
local s = getmetatable('').__fr_isolation
return {s.counter(0), s.t.value, s.t == s.alias, s.t.self == s.t,
        s.envfn(), getmetatable(s.proxy).value, s.root == getmetatable(''),
        cjson.encode_number_precision()}
"#;
        let expected = run(check, &mut store).unwrap();
        assert_eq!(
            expected,
            RespFrame::Array(Some(vec![
                RespFrame::Integer(10),
                RespFrame::Integer(10),
                RespFrame::Integer(1),
                RespFrame::Integer(1),
                RespFrame::BulkString(Some(b"parent".to_vec())),
                RespFrame::Integer(3),
                RespFrame::Integer(1),
                RespFrame::Integer(11),
            ]))
        );
        for panic_after_mutation in [false, true] {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _isolated = IsolationScope::enter();
                run(
                    br#"
local mt = getmetatable('')
local s = mt.__fr_isolation
s.counter(5)
s.t.value = 99
setfenv(s.envfn, {marker = 'isolated'})
getmetatable(s.proxy).value = 44
s.t.self = {}
mt.__fr_isolation = {replacement = true}
cjson.encode_number_precision(3)
return 1
"#,
                    &mut store,
                )
                .unwrap();
                if panic_after_mutation {
                    panic!("exercise isolated debugger unwind");
                }
            }));
            assert_eq!(outcome.is_err(), panic_after_mutation);
            assert_eq!(run(check, &mut store).unwrap(), expected);
        }
    }

    #[test]
    fn isolated_coroutines_restore_suspended_continuations_and_cycles() {
        let _gc = LuaGcScope::enter();
        let _restore = IsolationScope::enter();
        let fixture_mark = crate::lua_eval::lua_gc_registry_len();
        let mut store = Store::new();
        run(
            br#"
local s = {}
local co
co = coroutine.create(function()
    coroutine.yield(co)
    return (function(t, n) t.value = t.value + n; return t.value end)(
        {value = 3}, coroutine.yield(4))
end)
s.co = co
s.wrapped = coroutine.wrap(function() coroutine.yield(7); return 8 end)
coroutine.resume(co)
coroutine.resume(co)
s.wrapped()
getmetatable('').__fr_isolation = s
return 1
"#,
            &mut store,
        )
        .unwrap();
        // The only reference to the {value=3} argument is in a suspended call
        // continuation; collection must retain it, and the co -> upvalue -> co
        // cycle must terminate the reachability walk.
        crate::lua_eval::LUA_GC_REGISTRY.with(|registry| {
            crate::lua_eval::lua_gc_break_cycles(registry.borrow().iter().skip(fixture_mark));
        });
        for _ in 0..3 {
            let _isolated = IsolationScope::enter();
            assert_eq!(
                run(
                    br#"local s=getmetatable('').__fr_isolation
local ok,n=coroutine.resume(s.co,10)
return {ok,n,s.wrapped(),coroutine.status(s.co)}"#,
                    &mut store,
                )
                .unwrap(),
                RespFrame::Array(Some(vec![
                    RespFrame::Integer(1),
                    RespFrame::Integer(13),
                    RespFrame::Integer(8),
                    RespFrame::BulkString(Some(b"dead".to_vec())),
                ]))
            );
        }
        assert_eq!(
            run(
                br#"local s=getmetatable('').__fr_isolation
local ok,n=coroutine.resume(s.co,2)
return {ok,n,s.wrapped()}"#,
                &mut store,
            )
            .unwrap(),
            RespFrame::Array(Some(vec![
                RespFrame::Integer(1),
                RespFrame::Integer(5),
                RespFrame::Integer(8),
            ]))
        );
    }

    #[test]
    fn isolated_new_cycles_are_reclaimed_after_restoring_shared_roots() {
        let _restore = IsolationScope::enter();
        let mut store = Store::new();
        let baseline = crate::lua_eval::lua_test_live_tables();
        for _ in 0..4 {
            {
                let _gc = LuaGcScope::enter();
                let _isolated = IsolationScope::enter();
                run(
                    br#"local mt=getmetatable('')
local t={}; t.self=t
local co; co=coroutine.create(function() coroutine.yield(co) end)
t.co=co; coroutine.resume(co)
mt.__fr_isolated_cycle=t; mt.__fr_isolated_self=mt
return 1"#,
                    &mut store,
                )
                .unwrap();
            }
            assert_eq!(crate::lua_eval::lua_test_live_tables(), baseline);
        }
    }

    #[test]
    fn isolated_coroutine_with_only_a_vararg_self_reference_is_reclaimed() {
        let _restore = IsolationScope::enter();
        let mut store = Store::new();
        for _ in 0..4 {
            let weak = {
                let _gc = LuaGcScope::enter();
                let _isolated = IsolationScope::enter();
                run(
                    br#"getmetatable('').__fr_isolated_co=coroutine.create(function(...)
coroutine.yield()
end)
coroutine.resume(getmetatable('').__fr_isolated_co,getmetatable('').__fr_isolated_co)
return 1"#,
                    &mut store,
                )
                .unwrap();
                let LuaValue::Coroutine(coroutine) =
                    lua_string_metatable().get(&LuaValue::Str(b"__fr_isolated_co".to_vec()))
                else {
                    panic!("expected suspended coroutine");
                };
                let weak = Rc::downgrade(&coroutine.inner);
                drop(coroutine);
                weak
            };
            assert!(
                weak.upgrade().is_none(),
                "isolated varargs retained a coroutine cycle"
            );
        }
    }
}
