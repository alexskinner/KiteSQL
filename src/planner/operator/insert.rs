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
use crate::planner::{fmt_table, Explain, ExprRef, MetaArena};
use crate::types::visitor::TypeDisplayVisitor;
use kite_sql_serde_macros::ReferenceSerialization;

#[derive(Debug, PartialEq, Eq, Clone, Hash, ReferenceSerialization)]
pub struct InsertOperator {
    pub(crate) table: DmlTable,
    pub is_overwrite: bool,
    pub identity_zero_generates: bool,
    /// Output each written row, in the table's columns, instead of the inserted count, for
    /// the `Project` that `RETURNING` binds over it.
    pub return_rows: bool,
    pub on_conflict: Option<OnConflictUpdate>,
}

/// `ON CONFLICT [(cols)] DO UPDATE SET ...`
///
/// Values are evaluated against the existing row (`0..n`) followed by the proposed row
/// (`n..2n`). Unqualified column refs read the existing row; `EXCLUDED.col` reads the proposed
/// row. An empty `conflict_columns` matches any primary or unique key, as in MySQL.
#[derive(Debug, PartialEq, Eq, Clone, Hash, ReferenceSerialization)]
pub struct OnConflictUpdate {
    pub conflict_columns: Vec<usize>,
    pub assignments: Vec<(usize, ExprRef)>,
}

impl Explain for InsertOperator {
    fn fmt<A: MetaArena + ?Sized>(
        &self,
        arena: &A,
        _type_visitor: &dyn TypeDisplayVisitor,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        f.write_str("Insert ")?;
        fmt_table(self.table.table_id, arena, f)?;
        write!(f, ", Is Overwrite: {}", self.is_overwrite)?;
        if self.on_conflict.is_some() {
            f.write_str(", On Conflict: Do Update")?;
        }
        Ok(())
    }
}
