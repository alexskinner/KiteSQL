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

pub(crate) mod analyze;
#[cfg(feature = "copy")]
pub(crate) mod copy_from_file;
#[cfg(feature = "copy")]
pub(crate) mod copy_to_file;
pub(crate) mod delete;
pub(crate) mod foreign_key;
pub(crate) mod insert;
pub(crate) mod update;

use crate::catalog::table::DmlTable;
use crate::catalog::{TableCatalog, TableId};
use crate::errors::DatabaseError;
use crate::execution::dml::foreign_key::{
    check_children, check_parents, children_of, KeyChange, ParentChange,
};
use crate::execution::ExecContext;
use crate::maybe_async::MaybeSync;
use crate::planner::MetaArena;
use crate::storage::StorageTransaction;
use crate::types::constraint::{CheckConstraint, ConstraintId, ForeignKeyConstraint};
use crate::types::index::{Index, IndexKey, IndexMeta, IndexMetaRef};
use crate::types::tuple::{Input, Tuple, TupleId, TupleImpl, TupleLike};
use crate::types::value::DataValue;
use std::borrow::Cow;
use std::collections::VecDeque;

#[derive(Clone, Copy)]
pub(crate) enum IndexWrite {
    Add,
    Remove,
}

#[maybe_async]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn write_index_entries<'a, 'i, T, M, R>(
    arena: &mut ExecContext<'_, 'a, '_, T>,
    plan_arena: &M,
    write: IndexWrite,
    table_id: TableId,
    indexes: impl IntoIterator<Item = &'i IndexMetaRef>,
    row: &R,
    tuple_id: &TupleId,
) -> Result<(), DatabaseError>
where
    T: StorageTransaction + 'a,
    M: MetaArena + ?Sized,
    R: TupleLike + ?Sized + MaybeSync,
{
    let (transaction, table_codec) = arena.transaction_codec_mut();
    for &index in indexes {
        let meta = plan_arena.index(index);
        let key = IndexKey::new(meta, row);
        let index = Index::from_meta(meta, &key);
        match write {
            IndexWrite::Add => {
                transaction
                    .add_index(table_codec, table_id, index, tuple_id)
                    .await?
            }
            IndexWrite::Remove => {
                transaction
                    .del_index(table_codec, table_id, &index, tuple_id)
                    .await?
            }
        }
    }
    Ok(())
}

pub(crate) struct UpdatedRow<'a> {
    pub(crate) row: &'a TupleImpl,
    pub(crate) changes: &'a [(usize, DataValue)],
}

impl Input for UpdatedRow<'_> {
    fn width(&self) -> usize {
        Input::width(self.row)
    }

    fn column(&self, position: usize) -> Cow<'_, DataValue> {
        match self
            .changes
            .iter()
            .find(|(changed, _)| *changed == position)
        {
            Some((_, value)) => Cow::Borrowed(value),
            None => Input::column(self.row, position),
        }
    }
}

#[maybe_async]
pub(crate) async fn update_row<'a, T, M>(
    arena: &mut ExecContext<'_, 'a, '_, T>,
    plan_arena: &M,
    table: &DmlTable,
    catalog: &TableCatalog,
    row: &mut TupleImpl,
    changes: &mut Vec<(usize, DataValue)>,
    changed: &mut VecDeque<KeyChange>,
) -> Result<(), DatabaseError>
where
    T: StorageTransaction + 'a,
    M: MetaArena + 'a,
{
    for (position, value) in changes.iter() {
        let column = plan_arena.column(table.columns[*position]);
        if value.is_null() && (!column.nullable() || column.desc().is_primary()) {
            return Err(DatabaseError::not_null_column(column.name().to_string()));
        }
    }
    let new_row = UpdatedRow {
        row: &*row,
        changes,
    };
    CheckConstraint::check_row(&table.checks, plan_arena, &new_row)?;

    let is_updated = |position| changes.iter().any(|(changed, _)| *changed == position);
    let foreign_keys = catalog.foreign_keys_reading(is_updated);
    check_parents(arena, plan_arena, catalog, foreign_keys, &new_row).await?;

    let references = catalog.referenced_by_reading(is_updated, plan_arena);
    let change = ParentChange::Update(&new_row, changed);
    check_children(arena, plan_arena, catalog, references, &*row, change).await?;

    let (table_id, indexes) = (table.table_id, &table.indexes);
    let old_pk = row.pk().cloned().ok_or(DatabaseError::PrimaryKeyNotFound)?;
    let remove = IndexWrite::Remove;
    write_index_entries(arena, plan_arena, remove, table_id, indexes, &*row, &old_pk).await?;

    for (position, value) in changes.drain(..) {
        row[position] = value;
    }
    let new_pk = Tuple::primary_projection(&table.primary_key_indices, &*row);
    let is_overwrite = new_pk == old_pk;
    if !is_overwrite {
        let (transaction, table_codec) = arena.transaction_codec_mut();
        transaction
            .remove_tuple(table_codec, table_id, &old_pk)
            .await?;
    }
    let add = IndexWrite::Add;
    write_index_entries(arena, plan_arena, add, table_id, indexes, &*row, &new_pk).await?;

    row.set_pk(Some(new_pk));
    let (transaction, table_codec) = arena.transaction_codec_mut();
    let stamp = if is_overwrite { 0 } else { table_codec.stamp() };
    table_codec
        .with_stamp(stamp, async |table_codec| {
            transaction
                .append_tuple(
                    table_codec,
                    table_id,
                    &*row,
                    &table.serializers,
                    is_overwrite,
                )
                .await
        })
        .await
}

/// Applies queued ON UPDATE CASCADE key changes after the statement's rows.
/// No-op when the queue is empty. Boxed under async so ExecNode futures stay small.
#[maybe_async]
pub(crate) async fn follow_keys<'a, T, M>(
    arena: &mut ExecContext<'_, 'a, '_, T>,
    plan_arena: &M,
    changed: &mut VecDeque<KeyChange>,
) -> Result<(), DatabaseError>
where
    T: StorageTransaction + 'a,
    M: MetaArena + 'a,
{
    if changed.is_empty() {
        return Ok(());
    }
    #[cfg(feature = "async")]
    {
        Box::pin(follow_keys_inner(arena, plan_arena, changed)).await
    }
    #[cfg(not(feature = "async"))]
    {
        follow_keys_inner(arena, plan_arena, changed).await
    }
}

#[maybe_async]
async fn follow_keys_inner<'a, T, M>(
    arena: &mut ExecContext<'_, 'a, '_, T>,
    plan_arena: &M,
    changed: &mut VecDeque<KeyChange>,
) -> Result<(), DatabaseError>
where
    T: StorageTransaction + 'a,
    M: MetaArena + 'a,
{
    let mut set_tables = Vec::new();
    let mut children = Vec::new();
    let mut changes = Vec::new();
    let mut row = TupleImpl::default();
    while let Some(change) = changed.pop_front() {
        let table_cache = arena.table_cache();
        let child = table_cache
            .get(&change.child)
            .ok_or(DatabaseError::TableNotFound)?;
        let foreign_key = child
            .foreign_key(change.foreign_key)
            .ok_or(DatabaseError::TableNotFound)?;
        children_of(
            arena,
            plan_arena,
            child,
            foreign_key,
            &change.old,
            &mut children,
        )
        .await?;
        let table = set_table(&mut set_tables, plan_arena, child, foreign_key)?;
        for (_, _, tuple_id) in children.drain(..) {
            if !read_row(arena, child, &tuple_id, &mut row).await? {
                continue;
            }
            for (i, column) in foreign_key.columns.iter().enumerate() {
                changes.push((column.position, change.new[i].clone()));
            }
            update_row(
                arena,
                plan_arena,
                table,
                child,
                &mut row,
                &mut changes,
                changed,
            )
            .await?;
        }
    }
    Ok(())
}

#[maybe_async]
pub(crate) async fn read_row<'a, T: StorageTransaction + 'a>(
    arena: &mut ExecContext<'_, 'a, '_, T>,
    table: &TableCatalog,
    tuple_id: &TupleId,
    row: &mut TupleImpl,
) -> Result<bool, DatabaseError> {
    let TupleImpl::Tuple(row) = row else {
        unreachable!("rows are read into a plain tuple");
    };
    let (transaction, table_codec) = arena.transaction_codec_mut();
    transaction
        .get_tuple_by_id_into(
            table_codec,
            table.id(),
            tuple_id,
            table.serializers(),
            table.columns_len(),
            row,
        )
        .await
}

pub(crate) fn set_table<'t>(
    set_tables: &'t mut Vec<(TableId, ConstraintId, DmlTable)>,
    plan_arena: &(dyn MetaArena + '_),
    child: &TableCatalog,
    foreign_key: &ForeignKeyConstraint,
) -> Result<&'t DmlTable, DatabaseError> {
    let made = set_tables
        .iter()
        .position(|(table_id, id, _)| *table_id == child.id() && *id == foreign_key.id);
    let i = match made {
        Some(i) => i,
        None => {
            // A cascade that moves the child's primary key must rewrite every secondary index.
            let moves = foreign_key.reads(|read| child.primary_key_indices().contains(&read));
            let reads = |index: &IndexMeta| {
                moves
                    || index
                        .columns
                        .iter()
                        .any(|column| foreign_key.reads(|read| read == column.position))
            };
            let checks = |check: &CheckConstraint, arena: &dyn MetaArena| {
                check.reads(arena, |position| foreign_key.reads(|read| read == position))
            };
            let table = child.dml_table(plan_arena, reads, checks)?;
            set_tables.push((child.id(), foreign_key.id, table));
            set_tables.len() - 1
        }
    };
    Ok(&set_tables[i].2)
}
