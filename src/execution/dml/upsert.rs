// Copyright 2024 KipData/KiteSQL
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::catalog::table::DmlTable;
use crate::catalog::TableCatalog;
use crate::errors::DatabaseError;
use crate::execution::dml::delete::read_row;
use crate::execution::dml::foreign_key::run_actions;
use crate::execution::dml::update_row;
use crate::execution::ExecContext;
use crate::planner::{ExprRef, MetaArena};
use crate::storage::table_codec::TableCodec;
use crate::storage::StorageTransaction;
use crate::types::index::{Index, IndexKey, IndexType};
use crate::types::tuple::{Tuple, TupleId, TupleImpl};

/// Look up a row that conflicts with `proposed` on the conflict target, or on any
/// primary or unique key when the target is empty (MySQL-style).
#[maybe_async]
pub(crate) async fn find_conflict<'a, T, M>(
    arena: &mut ExecContext<'_, 'a, '_, T>,
    plan_arena: &M,
    table: &DmlTable,
    proposed: &TupleImpl,
    conflict_columns: &[usize],
) -> Result<Option<TupleId>, DatabaseError>
where
    T: StorageTransaction + 'a,
    M: MetaArena + 'a,
{
    let proposed_pk = proposed
        .pk()
        .ok_or(DatabaseError::PrimaryKeyNotFound)?
        .clone();
    let check_primary = conflict_columns.is_empty()
        || conflict_columns == table.primary_key_indices.as_slice();
    if check_primary {
        let (transaction, table_codec) = arena.transaction_codec_mut();
        let exists = table_codec
            .with_tuple(table.table_id, &proposed_pk, None, async |key, _| {
                transaction.exists(key).await
            })
            .await?;
        if exists {
            return Ok(Some(proposed_pk));
        }
        if !conflict_columns.is_empty() {
            return Ok(None);
        }
    }

    for &index_ref in &table.indexes {
        let index_meta = plan_arena.index(index_ref);
        if !matches!(index_meta.ty, IndexType::Unique) {
            continue;
        }
        if !conflict_columns.is_empty()
            && !index_meta
                .columns
                .iter()
                .map(|column| column.position)
                .eq(conflict_columns.iter().copied())
        {
            continue;
        }
        let key = IndexKey::new(index_meta, proposed);
        let index = Index::from_meta(index_meta, &key);
        if index.is_unique_with_null() {
            if !conflict_columns.is_empty() {
                return Ok(None);
            }
            continue;
        }
        let (transaction, table_codec) = arena.transaction_codec_mut();
        let existing = table_codec
            .with_index(table.table_id, &index, Some(&proposed_pk), async |key, _| {
                let Some(bytes) = transaction.get_borrowed(key).await? else {
                    return Ok(None);
                };
                Ok(Some(TableCodec::decode_index(bytes.as_ref())?))
            })
            .await?;
        if existing.is_some() {
            return Ok(existing);
        }
        if !conflict_columns.is_empty() {
            return Ok(None);
        }
    }
    Ok(None)
}

/// Update the conflicting row through [`update_row`] / [`run_actions`].
///
/// Assignments are evaluated against the existing row followed by the proposed row, so
/// unqualified columns read the existing row and `EXCLUDED.col` reads the proposed one.
/// A repeated key within one statement updates the row again (MySQL style).
#[maybe_async]
pub(crate) async fn apply_upsert<'a, T, M>(
    arena: &mut ExecContext<'_, 'a, '_, T>,
    plan_arena: &M,
    table: &DmlTable,
    catalog: &TableCatalog,
    proposed: &TupleImpl,
    conflict_id: &TupleId,
    assignments: &[(usize, ExprRef)],
) -> Result<TupleImpl, DatabaseError>
where
    T: StorageTransaction + 'a,
    M: MetaArena + 'a,
{
    let mut row = TupleImpl::default();
    if !read_row(arena, catalog, conflict_id, &mut row).await? {
        return Err(DatabaseError::TupleIdNotFound(conflict_id.clone()));
    }
    let combined = TupleImpl::concat(
        row.clone(),
        TupleImpl::from(Tuple::new(
            proposed.pk().cloned(),
            proposed.iter().cloned().collect(),
        )),
        Some(conflict_id.clone()),
    );
    let mut changes = Vec::with_capacity(assignments.len());
    for (position, expr) in assignments {
        let value = plan_arena
            .expression(*expr)
            .eval(plan_arena, Some(&combined))?
            .into_owned();
        changes.push((*position, value));
    }

    let mut cascaded = Vec::new();
    let mut set_tables = Vec::new();
    let mut scratch = TupleImpl::default();
    update_row(
        arena,
        plan_arena,
        table,
        catalog,
        &mut row,
        &mut changes,
        &mut cascaded,
    )
    .await?;
    run_actions(
        arena,
        plan_arena,
        &mut cascaded,
        &mut set_tables,
        &mut changes,
        &mut scratch,
    )
    .await?;
    Ok(row)
}

// GRCOV_EXCL_START
#[cfg(all(test, feature = "parser", not(target_arch = "wasm32")))]
#[maybe_async]
mod tests {
    use crate::db::DataBaseBuilder;
    use crate::errors::DatabaseError;
    use crate::types::value::DataValue;

    async fn query(
        db: &crate::db::Database<impl crate::storage::Storage>,
        sql: &str,
    ) -> Result<Vec<Vec<DataValue>>, DatabaseError> {
        let mut iter = db.run(sql).await?;
        let mut rows = Vec::new();
        while let Some(row) = iter.next_tuple(|_, row| row.take_values()).await? {
            rows.push(row);
        }
        iter.done().await?;
        Ok(rows)
    }

    #[test]
    async fn upsert_updates_on_primary_and_unique_conflict() -> Result<(), DatabaseError> {
        let storage = crate::storage::new_test_storage().await;
        let mut db = DataBaseBuilder::path(".").build_with_storage(storage)?;
        db.ddl("create table t (id int primary key, u int unique, v int)")
            .await?;
        db.run("insert into t values (1, 10, 100), (2, 20, 200)")
            .await?
            .done()
            .await?;

        db.run("insert into t values (1, 11, 101) on conflict (id) do update set v = excluded.v")
            .await?
            .done()
            .await?;

        assert_eq!(
            query(&db, "select id, u, v from t order by id").await?,
            vec![
                vec![
                    DataValue::Int32(1),
                    DataValue::Int32(10),
                    DataValue::Int32(101)
                ],
                vec![
                    DataValue::Int32(2),
                    DataValue::Int32(20),
                    DataValue::Int32(200)
                ],
            ]
        );

        db.run("insert into t values (3, 20, 300) on conflict do update set v = excluded.v")
            .await?
            .done()
            .await?;
        assert_eq!(
            query(&db, "select id, u, v from t where id = 2").await?,
            vec![vec![
                DataValue::Int32(2),
                DataValue::Int32(20),
                DataValue::Int32(300)
            ]]
        );
        Ok(())
    }
}
// GRCOV_EXCL_STOP
