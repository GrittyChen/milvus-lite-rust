//! 单个 collection 的引擎：写入校验、按主键读取、计数、检索、索引定义与 load 状态。读路径基于不可变的
//! 列式读快照：稳定块引用与源映射、小块合并、主键读取准备。
//! 语义以 3.x 的 memtable 路径为准；与 3.x 不同之处见 0004「决策」与「阶段性差异」。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write as _;
use std::sync::Arc;

use serde_json::{Map, Value};

#[cfg(test)]
mod bm25_batch_tests;
#[cfg(test)]
mod chunk_layout_tests;
#[cfg(test)]
mod filter_parallel_tests;
#[cfg(test)]
mod memtable_sparse_tests;
mod partition_key;

use crate::compute::Compute;
use crate::data::{
    ColumnData, FloatBuf, InputValues, InsertBatch, META_FIELD, Pk, PkMap, Rows, check_column_len,
    field_dim,
};
use crate::error::{EngineError, Result, py_float_repr, py_json_repr, py_repr, py_repr_list};
use crate::filter::PkLiteral;
use crate::flat;
use crate::index::{IndexRequest, IndexSpec, Metric, build_spec};
use crate::projection::{ApiKind, Projection};
use crate::rerank::boost::{self, BoostPlan, CompiledBoost, DISTANCE_FIELD, ID_FIELD};
use crate::rerank::pyval::PyVal;
use crate::schema::{CollectionSchema, DataType, FieldSchema};
use crate::storage::arrow_data::DecodedData;
use crate::storage::recovery::RecoveredCollection;
use crate::storage::runtime::PersistentCollection;
use crate::storage::visibility::{SourceBits, SourceId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadState {
    Loaded,
    Released,
}

/// 查询向量。各种类都保留到引擎，以便在与 3.x 相同的位置报出相同的错误。
#[derive(Debug, Clone, PartialEq)]
pub enum QueryVectors {
    Dense(Vec<Vec<f32>>),
    /// 每条查询按 3.x `bytes_to_sparse` 解码后的 `(维度, 权重)`，尚未校验。
    Sparse(Vec<Vec<(u32, f32)>>),
    /// 文本查询：BM25 输出字段用它检索（0031），其余字段报 3.x 的错误。
    Text(Vec<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchRequest {
    /// 为空时取第一个 FLOAT_VECTOR 字段。
    pub anns_field: Option<String>,
    pub vectors: QueryVectors,
    /// 为空时用向量字段索引的度量；没有索引时用 COSINE（与 3.x 相同）。
    pub metric_type: Option<String>,
    pub limit: usize,
    pub offset: usize,
    pub output_fields: Vec<String>,
    /// 请求 `search_params` 中的 `params` 对象（3.x 的引擎检索参数）；稀疏检索按它校验调参项。
    pub params: Map<String, Value>,
    /// 3.x 的有效 top_k（`top_k + offset` 及分组、范围、boost 的放大）为负。`limit` 已按 0 截断；
    /// 稀疏检索在遇到有可检索行的数据源时报 `top_k must be a non-negative integer`（0030）。
    pub negative_top_k: bool,
}

/// 分组检索参数（0024）；`size` 为 3.x 解析后的 `group_size`（0 已换成 1，负数使每组留不下命中）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupBy {
    pub field: String,
    pub size: i64,
    pub strict: bool,
}

/// [`ReadSnapshot::search_boosted_in`] 的过滤、范围、分组与时区。
pub struct BoostedFilter<'a> {
    pub expr: &'a str,
    pub range: Option<SearchRange>,
    pub group: Option<GroupBy>,
    pub timezone: &'a crate::timezone::TimezoneSource<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SearchRange {
    pub radius: Option<f64>,
    pub range_filter: Option<f64>,
}

impl SearchRange {
    fn contains(self, metric: Metric, score: f32) -> bool {
        // 3.x 先将内部 float32 距离转换为公共 float64，再比较范围；响应舍入在此之后。
        let value = metric.public_f64(score);
        if metric.higher_is_better() {
            self.radius.is_none_or(|r| value > r) && self.range_filter.is_none_or(|r| value <= r)
        } else {
            self.radius.is_none_or(|r| value < r) && self.range_filter.is_none_or(|r| value >= r)
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hits {
    /// 与 `rows` 逐行对应的对外分数。
    pub scores: Vec<f32>,
    pub rows: Rows,
    /// 分组检索时与 `rows` 逐行对应的分组字段值（含空值），不依赖 `output_fields`；否则为 None。
    pub group_values: Option<ColumnData>,
    /// rerank 路径的 float64 对外分数（`scores` 是它们的 float32 存储）。`round_decimal` 作用在这个值上，
    /// 不再经过 `Metric::public_f64`：那个函数接收的是内部 float32，对这里的值会二次换算。
    pub public_scores: Option<Vec<f64>>,
    /// 同名字段盖掉 `$id` 时每个命中的 id。响应编码时才按主键类型做 `int()` / `str()`（错误在那里报）。
    pub id_overrides: Option<Vec<crate::rerank::pyval::PyVal>>,
    /// 公共 function chain 结束时有命中的 `$score` 是 `None`（0035）。3.x 在响应编码处才对分数做
    /// `round()` / `float()`，错误由那里报出；这些命中的分数此处是占位值。
    pub null_score: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchResult {
    pub projection: Projection,
    /// 实际使用的度量；没有查询向量时为 None。
    pub metric: Option<Metric>,
    /// 每个查询向量一组结果。
    pub hits: Vec<Hits>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueryResult {
    pub projection: Projection,
    pub rows: Rows,
}

/// 锁内取得的不可变读取视图，不包含全量主键索引或可变持久化状态。
#[derive(Debug)]
pub struct ReadSnapshot {
    name: String,
    schema: CollectionSchema,
    pk_pos: usize,
    vector_pos: Option<usize>,
    chunks: Vec<Chunk>,
    indexes: Vec<IndexSpec>,
    load_state: LoadState,
    deleted: bool,
    unusable: bool,
    /// 集合的稀疏倒排代号与取快照时的值（见 [`SparseCache::publish`]）。
    sparse_epoch: (Arc<std::sync::atomic::AtomicU64>, u64),
    bm25: Arc<[crate::schema::Bm25Function]>,
}

/// 主键在锁内定位，投影与结果复制在放锁后完成。
#[derive(Debug)]
pub struct GetSnapshot {
    // chunks 仅为命中块的子集，refs 的块下标已重映射；此私有视图不可用于全量检索。
    snapshot: ReadSnapshot,
    refs: Vec<RowRef>,
    projection: Projection,
}

impl GetSnapshot {
    pub fn name(&self) -> &str {
        self.snapshot.name()
    }
    pub fn schema(&self) -> &CollectionSchema {
        self.snapshot.schema()
    }
    pub fn read(&self) -> QueryResult {
        QueryResult {
            projection: self.projection.clone(),
            rows: self.snapshot.gather(&self.refs, &self.projection),
        }
    }
}

/// 一个查询排好的命中，尚未按投影取列（L2 rerank 要先在它上面执行链）。
struct Ranked {
    refs: Vec<RowRef>,
    scores: Vec<f32>,
    group_values: Option<ColumnData>,
    public: Option<Vec<f64>>,
    ids: Option<Vec<PyVal>>,
}

/// 引擎检索的结果。`boosted` 时 `$id` / `$distance` 已从 entity 剥掉。
struct Ranking {
    projection: Projection,
    metric: Option<Metric>,
    queries: Vec<Ranked>,
    boosted: bool,
}

/// [`ReadSnapshot::search_reranked_in`] 的 L2 函数与链尾参数。
pub struct Rerank<'a> {
    pub function: &'a crate::rerank::chain::L2Function,
    pub limit: i64,
    pub offset: i64,
}

/// HybridSearch 一路排好的候选，合并之前不取列。
pub struct RouteRanking(Ranking);

/// [`ReadSnapshot::rank_route`] 的过滤、时区与 boost（路由与顶层合并后的）。没有范围参数：3.x 的路由调用
/// `col.search` 时不传 radius / range_filter，子请求里的范围参数只在解析时做 float() 校验。
pub struct RouteFilter<'a> {
    pub expr: &'a str,
    pub timezone: &'a crate::timezone::TimezoneSource<'a>,
    pub boost: Option<&'a boost::BoostSpec>,
}

/// HybridSearch 的合并：顶层 `function_score` 有 L2 时用它，否则按 `rank_params`。
pub enum HybridMerge<'a> {
    /// `strategy` 与 `params` 是 `json.loads` 的原值（缺省分别为 `"rrf"` 与 `{}`）。
    RankParams {
        strategy: &'a PyVal,
        params: &'a PyVal,
    },
    Function(&'a crate::rerank::chain::L2Function),
}

/// 合并各路候选并执行 rerank 链（3.x `HybridSearch` 检索之后的部分）：先构造链（校验），再检查各路的
/// 查询数，然后合并、排序或分组、切片，按 `output_fields` 取列。`schema` 在没有任何一路时也要用来校验
/// L2 函数。
pub fn hybrid_merge(
    schema: &CollectionSchema,
    routes: &[(&ReadSnapshot, &RouteRanking)],
    merge: HybridMerge<'_>,
    tail: crate::rerank::chain::Tail,
    output_fields: &[String],
) -> Result<SearchResult> {
    use crate::rerank::chain::Chain;
    // 查询向量为空的路没有度量；gRPC 解码已拒绝空的 placeholder，这里只占位。
    let metrics: Vec<Metric> = routes
        .iter()
        .map(|(_, r)| r.0.metric.unwrap_or(Metric::Cosine))
        .collect();
    let group = tail.group.as_ref().map(|(field, _)| field.clone());
    let chain = match merge {
        HybridMerge::RankParams { strategy, params } => {
            Chain::rank_params(strategy, params, &metrics, tail)?
        }
        HybridMerge::Function(function) => Chain::build(function, schema, &metrics, tail)?,
    };
    let routes: Vec<(&ReadSnapshot, &Ranking)> = routes.iter().map(|(s, r)| (*s, &r.0)).collect();
    run_chain(
        schema,
        &routes,
        &chain,
        Projection::new(schema, output_fields, ApiKind::Search),
        group.as_deref(),
    )
}

/// 在各路排好的候选上执行 L2 链并取列（Search + L2 只有一路）。候选行是扁平模型（设计第 7 节）：
/// entity 是这一路的投影，经过 boost 的路已剥掉 `$id` / `$distance`；合并时 entity 取第一次出现的那一路。
fn run_chain(
    schema: &CollectionSchema,
    routes: &[(&ReadSnapshot, &Ranking)],
    chain: &crate::rerank::chain::Chain,
    requested: Projection,
    group: Option<&str>,
) -> Result<SearchResult> {
    use crate::rerank::chain::{DECAY_SCORE_FIELD, GROUP_SCORE_FIELD, SCORE_FIELD};
    let nqs: Vec<usize> = routes.iter().map(|(_, r)| r.queries.len()).collect();
    chain.check_inputs(&nqs)?;
    let pk_value = |snapshot: &ReadSnapshot, at: RowRef| match pk_at(
        &snapshot.chunks[at.chunk].columns[snapshot.pk_pos],
        at.row,
    ) {
        Pk::Int64(i) => PyVal::Int(i),
        Pk::VarChar(s) => PyVal::Str(s),
    };
    let nq = nqs.first().copied().unwrap_or(0);
    // 每个查询的候选来源：（第几路, 行），链里的 `source` 是这里的下标。
    let mut picks: Vec<Vec<(usize, RowRef)>> = Vec::with_capacity(nq);
    let mut queries = Vec::with_capacity(nq);
    for q in 0..nq {
        let mut sources = Vec::new();
        let mut per_route = Vec::with_capacity(routes.len());
        for (r, (snapshot, ranking)) in routes.iter().enumerate() {
            let query = &ranking.queries[q];
            let metric = ranking.metric.unwrap_or(Metric::Cosine);
            let mut rows = Vec::with_capacity(query.refs.len());
            for (i, &at) in query.refs.iter().enumerate() {
                let id = query
                    .ids
                    .as_ref()
                    .map_or_else(|| pk_value(snapshot, at), |ids| ids[i].clone());
                // 链只消费 float64 对外分数（两空间契约）：没有 boost 时由 float32 分数按 3.x 的换算还原。
                let public = query
                    .public
                    .as_ref()
                    .map_or_else(|| metric.public_f64(query.scores[i]), |p| p[i]);
                // 3.x `hit_score_for_chain`：只有 BM25 在链的入口取负（对外距离是 `-score`，链要正分）。
                let public = if metric == Metric::Bm25 {
                    -public
                } else {
                    public
                };
                rows.push(chain.row(sources.len(), id, public, |name| {
                    snapshot.entity_value(at, name, &ranking.projection, ranking.boosted)
                })?);
                sources.push((r, at));
            }
            per_route.push(rows);
        }
        picks.push(sources);
        queries.push(per_route);
    }
    let results = chain.execute(queries)?;

    let group_pos = group.and_then(|g| schema.fields.iter().position(|f| f.name == g));
    let decay_field = schema.field(DECAY_SCORE_FIELD).filter(|f| !f.is_primary);
    let decay_key = chain.has_decay()
        && schema.field(DECAY_SCORE_FIELD).is_none()
        && dynamic_key_visible(schema, &requested, DECAY_SCORE_FIELD);
    let mut hits = Vec::with_capacity(results.len());
    for (rows, sources) in results.into_iter().zip(&picks) {
        let chosen: Vec<(&ReadSnapshot, RowRef, bool)> = rows
            .iter()
            .map(|r| {
                let (route, at) = sources[r.source];
                (routes[route].0, at, routes[route].1.boosted)
            })
            .collect();
        let public: Vec<f64> = rows
            .iter()
            .map(|r| match r.score {
                PyVal::Float(f) => f,
                _ => f64::NAN,
            })
            .collect();
        let overridden = routes
            .iter()
            .any(|(_, r)| r.queries.iter().any(|q| q.ids.is_some()))
            || rows
                .iter()
                .zip(&chosen)
                .any(|(r, (snapshot, at, _))| r.id != pk_value(snapshot, *at));
        let group_values = match group_pos {
            Some(pos) => {
                let field = &schema.fields[pos];
                let name = field.name.as_str();
                // 虚拟列与主键（不在 entity 里）取链里的值，其余复制存储列；被 boost 剥掉的 `$distance` 是空值。
                let computed = field.is_primary
                    || matches!(
                        name,
                        ID_FIELD | SCORE_FIELD | DECAY_SCORE_FIELD | GROUP_SCORE_FIELD
                    );
                let mut column = if computed {
                    crate::rerank::pyval::python_column(field)
                } else {
                    ColumnData::empty(field)
                };
                for (row, (snapshot, at, boosted)) in rows.iter().zip(&chosen) {
                    if computed {
                        column.append_column(&crate::rerank::pyval::python_cell(
                            field,
                            &chain.get(row, name),
                        )?);
                    } else if *boosted && name == DISTANCE_FIELD {
                        column.push_row(&ColumnData::nulls(field, 1), 0);
                    } else {
                        column.push_row(&snapshot.chunks[at.chunk].columns[pos], at.row);
                    }
                }
                Some(column)
            }
            None => None,
        };
        let mut out = gather_rows(
            schema,
            &requested,
            chosen
                .iter()
                .map(|(snapshot, at, _)| (&snapshot.chunks[at.chunk], at.row, snapshot.pk_pos)),
        );
        strip_rows(
            schema,
            &mut out,
            &[ID_FIELD, SCORE_FIELD, GROUP_SCORE_FIELD],
            None,
        );
        // boost 只剥掉经过它的那些路的 `$distance`（Search + L2 只有一路，要么全剥要么不剥）。
        let boosted: Vec<bool> = chosen.iter().map(|(_, _, b)| *b).collect();
        if boosted.iter().all(|b| *b) {
            strip_rows(schema, &mut out, &[DISTANCE_FIELD], None);
        } else if boosted.contains(&true) {
            strip_rows(schema, &mut out, &[DISTANCE_FIELD], Some(&boosted));
        }
        if chain.has_decay() {
            if let Some(field) = decay_field
                && let Some((_, column)) =
                    out.fields.iter_mut().find(|(n, _)| n == DECAY_SCORE_FIELD)
            {
                let mut factors = crate::rerank::pyval::python_column(field);
                for row in &rows {
                    factors.append_column(&crate::rerank::pyval::python_cell(
                        field,
                        &chain.get(row, DECAY_SCORE_FIELD),
                    )?);
                }
                *column = factors;
            }
            if decay_key {
                let mut factors = Vec::with_capacity(rows.len());
                for (meta, row) in out.meta.iter_mut().flatten().zip(&rows) {
                    // decay 链给每一行都写了浮点因子（可能是 NaN）。
                    let factor = match chain.get(row, DECAY_SCORE_FIELD) {
                        PyVal::Float(f) => f,
                        _ => f64::NAN,
                    };
                    meta.insert(DECAY_SCORE_FIELD.to_owned(), Value::Null);
                    factors.push(factor);
                }
                out.meta_float = Some((DECAY_SCORE_FIELD.to_owned(), factors));
            }
        }
        hits.push(Hits {
            scores: public.iter().map(|s| *s as f32).collect(),
            rows: out,
            group_values,
            public_scores: Some(public),
            id_overrides: overridden.then(|| rows.into_iter().map(|r| r.id).collect()),
            null_score: false,
        });
    }
    Ok(SearchResult {
        projection: requested,
        metric: routes.first().and_then(|(_, r)| r.metric),
        hits,
    })
}

/// 把 entity 里的这些名字去掉：同名的非主键 schema 字段换成空值占位，动态键删除。`only` 给出时只作用在
/// 为真的行上。
fn strip_rows(schema: &CollectionSchema, rows: &mut Rows, names: &[&str], only: Option<&[bool]>) {
    let len = rows.len();
    for (name, column) in &mut rows.fields {
        if names.contains(&name.as_str())
            && let Some(field) = schema.field(name)
            && !field.is_primary
        {
            *column = match only {
                Some(mask) => column.blank_rows(field, mask),
                None => ColumnData::nulls(field, len),
            };
        }
    }
    for (i, meta) in rows.meta.iter_mut().flatten().enumerate() {
        if only.is_some_and(|mask| !mask[i]) {
            continue;
        }
        for name in names {
            meta.shift_remove(*name);
        }
    }
}

/// 按投影取列；`rows` 是（块, 行, 主键列位置），可以来自不同的读快照（HybridSearch 各路的分区不同）。
fn gather_rows<'c>(
    schema: &CollectionSchema,
    projection: &Projection,
    rows: impl Iterator<Item = (&'c Chunk, usize, usize)> + Clone,
) -> Rows {
    let pks = rows
        .clone()
        .map(|(chunk, row, pk_pos)| pk_at(&chunk.columns[pk_pos], row))
        .collect();
    let fields = projection
        .schema_fields
        .iter()
        .map(|&i| {
            let field = &schema.fields[i];
            let mut column = ColumnData::empty(field);
            for (chunk, row, _) in rows.clone() {
                column.push_row(&chunk.columns[i], row);
            }
            (field.name.clone(), column)
        })
        .collect();
    let meta = schema.enable_dynamic_field.then(|| {
        rows.map(|(chunk, row, _)| {
            let full = chunk.meta.as_ref().and_then(|m| m.get(row));
            match full {
                // 3.x 以 `sort_keys=True` 保存 `$meta`，读回的 dict 按 key 排序；rerank 链之后
                // 新写入的 key（`_decay_score`）排在最后，所以排序在这里做，输出保留顺序。
                Some(full) if projection.all_dynamic => {
                    let mut sorted = full.clone();
                    sorted.sort_keys();
                    sorted
                }
                Some(full) => projection
                    .dynamic_keys
                    .iter()
                    .filter_map(|k| full.get(k).map(|v| (k.clone(), v.clone())))
                    .collect(),
                None => Map::new(),
            }
        })
        .collect()
    });
    Rows {
        pks,
        fields,
        meta,
        meta_float: None,
    }
}

/// 检索的过滤、范围、分组与时区来源，一起传给内部实现。
struct FilterContext<'a> {
    expr: &'a str,
    range: Option<SearchRange>,
    group: Option<&'a GroupBy>,
    timezone: &'a crate::timezone::TimezoneSource<'a>,
    boost: Option<&'a BoostPlan>,
}

impl ReadSnapshot {
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn schema(&self) -> &CollectionSchema {
        &self.schema
    }

    /// 只决定并行切分：`anns_field` 无效时检索流程会按 3.x 的先后报错，这里用默认字段即可。
    fn blocking(&self, anns_field: Option<&str>) -> Blocking {
        let dim = resolve_anns_field(&self.schema, self.vector_pos, anns_field)
            .ok()
            .or(self.vector_pos)
            .map(|pos| &self.schema.fields[pos])
            .filter(|field| field.data_type.is_dense_vector())
            .map_or(1, |field| field_dim(field).max(DIM_FLOOR));
        Blocking::Auto((BLOCK_ELEMS / dim).max(1))
    }

    /// 在 `compute` 上并行计算（[0005](../../../docs/decisions/0005-search-thread-model.md)），
    /// 结果与串行计算逐位相同。
    pub fn search(&self, req: SearchRequest, compute: &Compute) -> Result<SearchResult> {
        let blocking = self.blocking(req.anns_field.as_deref());
        self.search_in_blocks(req, compute, blocking)
    }

    pub fn search_filtered(
        &self,
        req: SearchRequest,
        compute: &Compute,
        expr: &str,
    ) -> Result<SearchResult> {
        self.search_filtered_with_range(req, compute, expr, None)
    }

    pub fn search_filtered_with_range(
        &self,
        req: SearchRequest,
        compute: &Compute,
        expr: &str,
        range: Option<SearchRange>,
    ) -> Result<SearchResult> {
        self.search_grouped(req, compute, expr, range, None)
    }

    /// 分组检索（0024）：候选窗口、分组与 offset 的顺序沿用 3.x，见 `group_order`。
    pub fn search_grouped(
        &self,
        req: SearchRequest,
        compute: &Compute,
        expr: &str,
        range: Option<SearchRange>,
        group: Option<GroupBy>,
    ) -> Result<SearchResult> {
        self.search_grouped_in(
            req,
            compute,
            expr,
            range,
            group,
            &crate::timezone::TimezoneSource::none(),
        )
    }

    /// 同 [`Self::search_grouped`]；过滤里无偏移的 ISO 字面量按 `timezone` 的有效时区换算（0025）。
    pub fn search_grouped_in(
        &self,
        req: SearchRequest,
        compute: &Compute,
        expr: &str,
        range: Option<SearchRange>,
        group: Option<GroupBy>,
        timezone: &crate::timezone::TimezoneSource<'_>,
    ) -> Result<SearchResult> {
        let blocking = self.blocking(req.anns_field.as_deref());
        self.search_filtered_in_blocks(
            req,
            compute,
            blocking,
            FilterContext {
                expr,
                range,
                group: group.as_ref(),
                timezone,
                boost: None,
            },
        )
    }

    /// 同 [`Self::search_grouped_in`]，候选先过 boost（0026）：窗口放大，boost 之后再分组、切 offset。
    pub fn search_boosted_in(
        &self,
        req: SearchRequest,
        compute: &Compute,
        filter: BoostedFilter<'_>,
        boost: &BoostPlan,
    ) -> Result<SearchResult> {
        let blocking = self.blocking(req.anns_field.as_deref());
        self.search_filtered_in_blocks(
            req,
            compute,
            blocking,
            FilterContext {
                expr: filter.expr,
                range: filter.range,
                group: filter.group.as_ref(),
                timezone: filter.timezone,
                boost: Some(boost),
            },
        )
    }

    /// 带公共 function chain 的 Search（0035）：引擎按普通检索执行（`limit`、`offset`、分组、范围都照常，
    /// 不放大候选窗口），链作用在每个查询返回的命中上，只改变行的顺序、行数与分数；投影与不带链时相同。
    /// 链读到的 schema 字段直接从命中所在的列取值，不依赖 `output_fields`。
    pub fn search_chained_in(
        &self,
        req: SearchRequest,
        compute: &Compute,
        filter: BoostedFilter<'_>,
        chain: &crate::rerank::public::ValidatedChain,
    ) -> Result<SearchResult> {
        use crate::rerank::chain::SCORE_FIELD;
        use crate::rerank::public::Plan;
        let BoostedFilter {
            expr,
            range,
            group,
            timezone,
        } = filter;
        let plan = Plan::new(chain, &self.schema.fields[self.pk_pos].name)?;
        let blocking = self.blocking(req.anns_field.as_deref());
        let mut ranking = self.rank_in_blocks(
            req,
            compute,
            blocking,
            FilterContext {
                expr,
                range,
                group: group.as_ref(),
                timezone,
                boost: None,
            },
        )?;
        let Some(metric) = ranking.metric else {
            return Ok(self.finish(ranking));
        };
        let mut chunks = Vec::with_capacity(ranking.queries.len());
        for query in &ranking.queries {
            let mut rows = Vec::with_capacity(query.refs.len());
            for (i, &at) in query.refs.iter().enumerate() {
                let chunk = &self.chunks[at.chunk];
                let id = match pk_at(&chunk.columns[self.pk_pos], at.row) {
                    Pk::Int64(i) => PyVal::Int(i),
                    Pk::VarChar(s) => PyVal::Str(s),
                };
                // 3.x `hit_score_for_chain`：链的入口是 float64 对外分数，只有 BM25 取负；链之后不再取回。
                let public = metric.public_f64(query.scores[i]);
                let score = if metric == Metric::Bm25 {
                    -public
                } else {
                    public
                };
                rows.push(plan.row(i, id, score, |name| {
                    let pos = self
                        .schema
                        .fields
                        .iter()
                        .position(|f| f.name == name)
                        .ok_or_else(|| {
                            EngineError::Storage(format!(
                                "function chain input field {name} is missing from the schema"
                            ))
                        })?;
                    PyVal::from_field(&self.schema.fields[pos], &chunk.columns[pos], at.row)
                })?);
            }
            chunks.push(rows);
        }
        let group_pos = group
            .as_ref()
            .map(|g| self.resolve_group_field(&g.field))
            .transpose()?;
        let mut null_scores = Vec::with_capacity(ranking.queries.len());
        for (query, rows) in ranking.queries.iter_mut().zip(plan.execute(chunks)?) {
            let mut public = Vec::with_capacity(rows.len());
            let mut null_score = false;
            for row in &rows {
                // 3.x 的 `float(score)`：整数分数也转成浮点；`None` 留到响应编码处报错。
                public.push(match row.score() {
                    PyVal::None => {
                        null_score = true;
                        f64::NAN
                    }
                    score => score.to_float()?,
                });
            }
            let refs: Vec<RowRef> = rows.iter().map(|row| query.refs[row.source]).collect();
            query.group_values = group_pos.map(|pos| self.group_column(&refs, pos));
            query.scores = public.iter().map(|s| *s as f32).collect();
            query.public = Some(public);
            query.refs = refs;
            null_scores.push(null_score);
        }
        let mut result = self.finish(ranking);
        for (hits, null_score) in result.hits.iter_mut().zip(null_scores) {
            hits.null_score = null_score;
            // 3.x `_project_entity` 把名为 `$id` / `$score` 的名字从 entity 里去掉（与 0026 的 L2 链相同）。
            self.strip(&mut hits.rows, &[ID_FIELD, SCORE_FIELD]);
        }
        Ok(result)
    }

    /// Search + L2（0026 第 6、7 节，3.x `servicer.Search` 的 `l2_func` 分支）：引擎按
    /// `window::search_l2` 取候选（offset 为 0、分组关闭；有 boost 时引擎再按 boost 放大），再执行 L2 链。
    /// `req.limit` / `req.offset` 不使用，由 `rerank` 给出；`filter.group` 交给链的 `GroupByOp`，
    /// 不经过 0024 的字段校验，`strict` 被忽略。
    pub fn search_reranked_in(
        &self,
        req: SearchRequest,
        compute: &Compute,
        filter: BoostedFilter<'_>,
        boost: Option<&boost::BoostSpec>,
        rerank: Rerank<'_>,
    ) -> Result<SearchResult> {
        use crate::rerank::chain::{Chain, L2Function, Tail};
        let BoostedFilter {
            expr,
            range,
            group,
            timezone,
        } = filter;
        let window = crate::rerank::window::search_l2(
            rerank.limit,
            rerank.offset,
            group.as_ref().map(|g| g.size),
        );
        let top_k = usize::try_from(window.max(0)).unwrap_or(usize::MAX);
        let requested = Projection::new(&self.schema, &req.output_fields, ApiKind::Search);
        // 请求了输出字段时并上分组字段与 L2 的输入字段；没有请求时引擎本来就取全部字段。
        let mut search_fields = req.output_fields.clone();
        if !search_fields.is_empty() {
            let inputs: &[String] = match rerank.function {
                L2Function::Decay { inputs, .. } | L2Function::Model { inputs, .. } => inputs,
                _ => &[],
            };
            for name in group.iter().map(|g| &g.field).chain(inputs) {
                if !search_fields.contains(name) {
                    search_fields.push(name.clone());
                }
            }
        }
        // 引擎路径的 offset 为 0：boost 之后是 `hits[:top_k]`。
        let plan = boost.map(|spec| BoostPlan {
            spec: spec.clone(),
            keep: top_k,
            chained: true,
        });
        let blocking = self.blocking(req.anns_field.as_deref());
        let ranking = self.rank_in_blocks(
            SearchRequest {
                limit: top_k,
                offset: 0,
                output_fields: search_fields,
                negative_top_k: window < 0,
                ..req
            },
            compute,
            blocking,
            FilterContext {
                expr,
                range,
                group: None,
                timezone,
                boost: plan.as_ref(),
            },
        )?;
        let Some(metric) = ranking.metric else {
            return Ok(SearchResult {
                projection: requested,
                metric: None,
                hits: Vec::new(),
            });
        };
        let chain = Chain::build(
            rerank.function,
            &self.schema,
            &[metric],
            Tail {
                limit: rerank.limit,
                offset: rerank.offset,
                group: group.as_ref().map(|g| (g.field.clone(), g.size)),
            },
        )?;
        run_chain(
            &self.schema,
            &[(self, &ranking)],
            &chain,
            requested,
            group.as_ref().map(|g| g.field.as_str()),
        )
    }

    /// HybridSearch 的一路（3.x `HybridSearch` 循环里的 `col.search`）：`req.limit` 是
    /// `window::hybrid_route` 给出的窗口，offset 为 0、不分组；有 boost 时引擎再放大，boost 之后取
    /// `hits[:limit]`。`req.output_fields` 是这一路的投影（用户字段并上分组字段与 L2 输入字段）。
    pub fn rank_route(
        &self,
        req: SearchRequest,
        compute: &Compute,
        filter: RouteFilter<'_>,
    ) -> Result<RouteRanking> {
        let plan = filter.boost.map(|spec| BoostPlan {
            spec: spec.clone(),
            keep: req.limit,
            chained: true,
        });
        let blocking = self.blocking(req.anns_field.as_deref());
        let ranking = self.rank_in_blocks(
            SearchRequest { offset: 0, ..req },
            compute,
            blocking,
            FilterContext {
                expr: filter.expr,
                range: None,
                group: None,
                timezone: filter.timezone,
                boost: plan.as_ref(),
            },
        )?;
        Ok(RouteRanking(ranking))
    }

    /// 候选行 entity 里名字 `name` 的值：投影内的非主键 schema 字段或可见的动态键；boost 剥掉的
    /// `$id` / `$distance` 不在其中。
    fn entity_value(
        &self,
        at: RowRef,
        name: &str,
        projection: &Projection,
        boosted: bool,
    ) -> Result<Option<PyVal>> {
        if boosted && matches!(name, ID_FIELD | DISTANCE_FIELD) {
            return Ok(None);
        }
        let chunk = &self.chunks[at.chunk];
        if let Some(pos) = self.schema.fields.iter().position(|f| f.name == name) {
            if self.schema.fields[pos].is_primary || !projection.schema_fields.contains(&pos) {
                return Ok(None);
            }
            return PyVal::from_field(&self.schema.fields[pos], &chunk.columns[pos], at.row)
                .map(Some);
        }
        if !dynamic_key_visible(&self.schema, projection, name) {
            return Ok(None);
        }
        Ok(chunk
            .meta
            .as_ref()
            .and_then(|meta| meta[at.row].get(name))
            .map(PyVal::from_json))
    }

    fn search_in_blocks(
        &self,
        req: SearchRequest,
        compute: &Compute,
        blocking: Blocking,
    ) -> Result<SearchResult> {
        self.search_filtered_in_blocks(
            req,
            compute,
            blocking,
            FilterContext {
                expr: "",
                range: None,
                group: None,
                timezone: &crate::timezone::TimezoneSource::none(),
                boost: None,
            },
        )
    }

    fn search_filtered_in_blocks(
        &self,
        req: SearchRequest,
        compute: &Compute,
        blocking: Blocking,
        filter: FilterContext<'_>,
    ) -> Result<SearchResult> {
        let ranking = self.rank_in_blocks(req, compute, blocking, filter)?;
        Ok(self.finish(ranking))
    }

    /// 按投影取列；boost 之后虚拟列从 entity 剥掉：同名的 schema 字段输出空值占位，动态键不再出现。
    fn finish(&self, ranking: Ranking) -> SearchResult {
        let Ranking {
            projection,
            metric,
            queries,
            boosted,
        } = ranking;
        let hits = queries
            .into_iter()
            .map(|q| {
                let mut rows = self.gather(&q.refs, &projection);
                if boosted {
                    self.strip(&mut rows, &[ID_FIELD, DISTANCE_FIELD]);
                }
                Hits {
                    scores: q.scores,
                    rows,
                    group_values: q.group_values,
                    public_scores: q.public,
                    id_overrides: q.ids,
                    null_score: false,
                }
            })
            .collect();
        SearchResult {
            projection,
            metric,
            hits,
        }
    }

    /// 稀疏字段的候选（0030，3.x `_search_sparse`）。错误的先后与 3.x 相同：调参项 → 查询 → 过滤编译 →
    /// 逐个 segment（建倒排 → 过滤）→ MemTable（解码 → 过滤 → 规范化）。建倒排与打分在计算池上并行，
    /// 全部算完后按这个先后取第一个错误；结果与按 `RankedRow` 全序串行排序一致。
    /// BM25 输出字段（0031）：查询文本用输入字段的分词器切词；倒排不规范化、不校验；统计按数据源汇总，
    /// segment 计入全部物理行，MemTable 只计入存活且通过过滤的行；对外距离是 `-score`。
    /// MemTable 块同样按块缓存倒排（0048），出现任何异常、子集检查不通过、BM25 不满足整数条件或
    /// `negative_top_k` 时，MemTable 部分整体改走原路线。
    fn rank_sparse(
        &self,
        req: &SearchRequest,
        compute: &Compute,
        field_pos: usize,
        expr: &str,
        timezone: &crate::timezone::TimezoneSource<'_>,
        take: usize,
    ) -> Result<Vec<TopK>> {
        self.rank_sparse_impl(
            req,
            compute,
            field_pos,
            expr,
            timezone,
            take,
            FilterGrain::SERVICE,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn rank_sparse_impl(
        &self,
        req: &SearchRequest,
        compute: &Compute,
        field_pos: usize,
        expr: &str,
        timezone: &crate::timezone::TimezoneSource<'_>,
        take: usize,
        filter_grain: FilterGrain,
        force_memtable_fallback: bool,
    ) -> Result<Vec<TopK>> {
        self.rank_sparse_inner(
            req,
            compute,
            field_pos,
            expr,
            timezone,
            take,
            filter_grain,
            force_memtable_fallback,
            false,
        )
    }

    /// 仅测试对拍基准使用：禁用 0049 精确剪枝与共享阈值，走原路线 TAAT。
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn rank_sparse_taat_reference(
        &self,
        req: &SearchRequest,
        compute: &Compute,
        field_pos: usize,
        expr: &str,
        timezone: &crate::timezone::TimezoneSource<'_>,
        take: usize,
        filter_grain: FilterGrain,
        force_memtable_fallback: bool,
    ) -> Result<Vec<TopK>> {
        self.rank_sparse_inner(
            req,
            compute,
            field_pos,
            expr,
            timezone,
            take,
            filter_grain,
            force_memtable_fallback,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn rank_sparse_inner(
        &self,
        req: &SearchRequest,
        compute: &Compute,
        field_pos: usize,
        expr: &str,
        timezone: &crate::timezone::TimezoneSource<'_>,
        take: usize,
        filter_grain: FilterGrain,
        force_memtable_fallback: bool,
        force_taat: bool,
    ) -> Result<Vec<TopK>> {
        use crate::data::sparse;
        use crate::sparse_index::{self, Postings};
        let field = &self.schema.fields[field_pos];
        crate::index::check_sparse_tuning(
            &field.name,
            crate::index::sparse_metric(field),
            &req.params,
        )?;
        let query_error = |message: String| {
            EngineError::schema(format!(
                "sparse query field {}: {message}",
                py_repr(&field.name)
            ))
        };
        let bm25 = if field.is_function_output {
            let function = self
                .bm25
                .iter()
                .find(|function| function.output == field_pos)
                .ok_or_else(|| {
                    EngineError::Storage("BM25 output field has no producing function".into())
                })?;
            Some((function, self.bm25_tuning(&field.name)?))
        } else {
            None
        };
        let metric = if bm25.is_some() {
            Metric::Bm25
        } else {
            Metric::Ip
        };
        let queries: Vec<Vec<(u32, f32)>> = match (&req.vectors, bm25) {
            // 3.x `_prepare_sparse_queries`：BM25 输出字段只接受文本查询（稠密向量同样报这句）；查询词按首次
            // 出现的顺序、词频为权重，不经过 `normalize`（它会把顺序变成维度序）。
            (QueryVectors::Text(texts), Some((function, _))) => texts
                .iter()
                .map(|text| function.analyzer.term_frequencies(text))
                .collect(),
            (_, Some(_)) => {
                return Err(EngineError::schema(format!(
                    "BM25 field {} requires a text query, not a sparse vector",
                    py_repr(&field.name)
                )));
            }
            (QueryVectors::Sparse(rows), None) => rows
                .iter()
                .map(|pairs| sparse::normalize(pairs, true).map_err(query_error))
                .collect::<Result<_>>()?,
            (QueryVectors::Dense(_), None) => {
                return Err(query_error("sparse vector must be a dict, got list".into()));
            }
            (QueryVectors::Text(_), None) => {
                return Err(query_error("sparse vector must be a dict, got str".into()));
            }
        };
        let (predicate, record_filter) = if expr.is_empty() {
            (None, None)
        } else {
            let parsed = crate::filter::ParsedFilter::parse_with(expr, timezone)?;
            let predicate = crate::filter::Predicate::from_parsed(&parsed, &self.schema)?;
            let record = crate::filter::RecordFilter::compile(&parsed, &self.schema)?;
            (Some(predicate), record)
        };

        let mut chunks = self.chunks.clone();
        let ranges = source_ranges(&chunks);
        let (segments, memtable): (Vec<_>, Vec<_>) = ranges
            .into_iter()
            .partition(|range| chunks[range.start].generation == 0);
        let mem_active: Vec<usize> = memtable
            .iter()
            .flat_map(|range| range.clone())
            .filter(|&i| self.chunks[i].live.any_live())
            .collect();

        // 已提交块与 MemTable 块合并进同一次 `Compute::for_each` 构建：
        // 已提交块收录全部物理行；MemTable 块只收录建立时的全局存活行，快照有效位不是其子集时改走原路线。
        let mut postings: Vec<Option<Arc<Postings>>> = vec![None; chunks.len()];
        struct Build<'a> {
            chunk: usize,
            data: &'a ChunkData,
            /// 已提交块为 None（收录全部物理行）；MemTable 块为建立时的全局存活行位图。
            included: Option<SourceBits>,
            result: Option<Result<Postings>>,
        }
        let mut builds = Vec::new();
        for range in &segments {
            for i in range.clone() {
                if chunks[i].live.len == 0 {
                    continue;
                }
                match chunks[i].data.sparse.get(field_pos) {
                    Some(cached) => postings[i] = Some(cached),
                    None => builds.push(Build {
                        chunk: i,
                        data: &self.chunks[i].data,
                        included: None,
                        result: None,
                    }),
                }
            }
        }
        // 新路线不报告 MemTable 任何错误；负 top_k（由原路线按解码→过滤→规范化顺序报错）或测试强制回退时
        // 直接走原路线，不触碰 MemTable 缓存。
        let mut mem_fallback = force_memtable_fallback || req.negative_top_k;
        if !mem_fallback {
            for &i in &mem_active {
                match self.chunks[i].data.sparse.get(field_pos) {
                    Some(cached) => {
                        if cached
                            .included()
                            .is_some_and(|inc| self.chunks[i].live.is_subset_of(inc))
                        {
                            postings[i] = Some(cached);
                        } else {
                            mem_fallback = true;
                            break;
                        }
                    }
                    None => {
                        let global = self.chunks[i].global_live();
                        if !self.chunks[i].live.is_subset_of(global) {
                            mem_fallback = true;
                            break;
                        }
                        builds.push(Build {
                            chunk: i,
                            data: &self.chunks[i].data,
                            included: Some(global.clone()),
                            result: None,
                        });
                    }
                }
            }
            if mem_fallback {
                builds.retain(|b| b.included.is_none());
            }
        }
        if !builds.is_empty() {
            compute.for_each(&mut builds, |build| {
                let column = &build.data.columns[field_pos];
                let ColumnData::SparseFloatVector(rows) = column.values() else {
                    build.result = Some(Err(EngineError::Storage(
                        "sparse field column lost its type".into(),
                    )));
                    return;
                };
                let valid = |row| !column.is_null(row);
                build.result = Some(match build.included.take() {
                    None if bm25.is_some() => sparse_index::build_bm25_segment(rows, valid),
                    None => sparse_index::build_segment(rows, valid),
                    Some(included) if bm25.is_some() => {
                        sparse_index::build_bm25_memtable(rows, valid, included)
                    }
                    Some(included) => sparse_index::build_memtable(rows, valid, included),
                });
            });
        }
        let mut build_errors: HashMap<usize, EngineError> = HashMap::new();
        let (epoch, seen) = &self.sparse_epoch;
        for build in builds {
            let is_memtable = self.chunks[build.chunk].generation != 0;
            match build.result {
                Some(Ok(built)) => {
                    let built = Arc::new(built);
                    build.data.sparse.publish(field_pos, &built, epoch, *seen);
                    postings[build.chunk] = Some(built);
                }
                Some(Err(_)) if is_memtable => {
                    // MemTable 块构建失败不写入缓存，整体改走原路线。
                    mem_fallback = true;
                }
                Some(Err(error)) => {
                    build_errors.insert(build.chunk, error);
                }
                None => {
                    return Err(EngineError::Storage("sparse build task did not run".into()));
                }
            }
        }
        let contiguous_segments =
            (build_errors.is_empty() && !req.negative_top_k && !segments.is_empty())
                .then(|| {
                    let start = segments[0].start;
                    let mut end = start;
                    for range in &segments {
                        if range.start != end {
                            return None;
                        }
                        end = range.end;
                    }
                    Some(start..end)
                })
                .flatten();
        let mut segments_filtered = false;
        if let (Some(predicate), Some(seg_range)) = (&predicate, &contiguous_segments) {
            match filter_parallel(
                &mut chunks[seg_range.clone()],
                predicate,
                compute,
                filter_grain,
            ) {
                Batch::Adopted => segments_filtered = true,
                Batch::NotTried => {}
                Batch::Failed => {
                    chunks[seg_range.clone()].clone_from_slice(&self.chunks[seg_range.clone()]);
                }
            }
        }
        if !segments_filtered && !segments.is_empty() {
            let _serial = predicate.as_ref().map(|_| compute.serial_filter());
            for range in &segments {
                if let Some(i) = range.clone().find(|i| build_errors.contains_key(i)) {
                    return Err(build_errors.remove(&i).unwrap_or_else(|| {
                        EngineError::Storage("sparse build error vanished".into())
                    }));
                }
                if let Some(predicate) = &predicate {
                    filter_source(&mut chunks[range.clone()], predicate)?;
                }
                // 3.x 只对还有有效行的 segment 调用打分，负的 top_k 在那里才报错。
                if req.negative_top_k && chunks[range.clone()].iter().any(|c| c.live.any_live()) {
                    return Err(negative_top_k());
                }
            }
        }

        // MemTable（活跃代与冻结代，3.x 中是一个数据源）：优先走按块缓存路线，不满足条件时整体改走原路线。
        if !mem_fallback && !mem_active.is_empty() && bm25.is_some() {
            let exact = sparse_index::bm25_exact_abs_within_limit(mem_active.iter().map(|&i| {
                postings[i]
                    .as_deref()
                    .and_then(Postings::bm25_exact_abs_total)
            }));
            if !exact {
                mem_fallback = true;
            }
        }
        if !mem_fallback
            && !mem_active.is_empty()
            && let Some(filter) = &record_filter
            && !filter_memtable_blocks(&mut chunks, &mem_active, filter, compute, filter_grain)
        {
            mem_fallback = true;
        }
        type MemoryFallbackSource = (usize, Vec<(usize, usize)>, Postings);
        let memory_fallback: Option<MemoryFallbackSource> =
            if mem_fallback && !mem_active.is_empty() {
                let rank = self.chunks[memtable[0].start].source_rank;
                let (locations, built) = build_memtable_fallback(
                    &self.chunks,
                    &mem_active,
                    field_pos,
                    bm25.is_some(),
                    record_filter.as_ref(),
                    compute,
                    req.negative_top_k,
                )?;
                Some((rank, locations, built))
            } else {
                None
            };

        let mut tops: Vec<TopK> = queries.iter().map(|_| TopK::new(metric, take)).collect();
        if take == 0 || queries.is_empty() {
            return Ok(tops);
        }
        #[derive(Clone, Copy)]
        enum Unit<'a> {
            /// 已提交块或 MemTable 缓存块：按块内物理行号打分，数据源名次由 `rank` 给出。
            Block {
                chunk: usize,
                rank: usize,
                built: &'a Postings,
                /// 倒排中收录的行是否全部在当前快照（含过滤）中存活，可免逐行位图查找。
                all_live: bool,
            },
            /// MemTable 原路线：整体临时倒排，由 `locations` 映射回块与行号。
            MemoryFallback {
                rank: usize,
                locations: &'a [(usize, usize)],
                built: &'a Postings,
            },
        }
        impl<'a> Unit<'a> {
            fn built(&self) -> &'a Postings {
                match *self {
                    Self::Block { built, .. } | Self::MemoryFallback { built, .. } => built,
                }
            }
        }

        // 测试对拍基准路线：完整保留原 TAAT 逻辑（不走 0049 预解析、MaxScore 与共享阈值）。
        #[cfg(test)]
        if force_taat {
            let mut stats: Vec<(sparse_index::Bm25Source, Vec<Vec<Option<f32>>>)> = Vec::new();
            let mut source_stats = |blocks: &[&Postings]| -> Option<Option<usize>> {
                let Some((_, (k1, b))) = bm25 else {
                    return Some(None);
                };
                let source = sparse_index::Bm25Source::new(blocks, k1, b)?;
                let idf = queries.iter().map(|q| source.idf(blocks, q)).collect();
                stats.push((source, idf));
                Some(Some(stats.len() - 1))
            };
            struct RefLeaf<'a> {
                unit: Unit<'a>,
                source: Option<usize>,
                queries: std::ops::Range<usize>,
                tops: Vec<TopK>,
            }
            let mut units: Vec<(Unit, Option<usize>)> = Vec::new();
            for range in &segments {
                if !range.clone().any(|i| chunks[i].live.any_live()) {
                    continue;
                }
                let blocks: Vec<&Postings> = range
                    .clone()
                    .filter_map(|i| postings[i].as_deref())
                    .collect();
                let Some(source) = source_stats(&blocks) else {
                    continue;
                };
                for i in range.clone() {
                    if let Some(built) = &postings[i]
                        && chunks[i].live.any_live()
                    {
                        units.push((
                            Unit::Block {
                                chunk: i,
                                rank: chunks[i].source_rank,
                                built,
                                all_live: false,
                            },
                            source,
                        ));
                    }
                }
            }
            if let Some((rank, locations, built)) = &memory_fallback {
                if !locations.is_empty()
                    && let Some(source) = source_stats(&[built])
                {
                    units.push((
                        Unit::MemoryFallback {
                            rank: *rank,
                            locations,
                            built,
                        },
                        source,
                    ));
                }
            } else if !mem_active.is_empty() {
                let mem_rank = chunks[memtable[0].start].source_rank;
                let live_mem: Vec<(usize, &Postings)> = mem_active
                    .iter()
                    .filter_map(|&i| {
                        chunks[i]
                            .live
                            .any_live()
                            .then(|| postings[i].as_deref().map(|built| (i, built)))
                            .flatten()
                    })
                    .collect();
                if !live_mem.is_empty() {
                    let source = if let Some((_, (k1, b))) = bm25 {
                        let n: usize = live_mem
                            .iter()
                            .map(|&(i, _)| chunks[i].live.count_live())
                            .sum();
                        let total: f64 = live_mem
                            .iter()
                            .map(|&(i, built)| built.bm25_masked_total(&chunks[i].live))
                            .sum();
                        match sparse_index::Bm25Source::from_totals(n, total, k1, b) {
                            Some(source) => {
                                let idf = memtable_bm25_idf(
                                    &source, &live_mem, &chunks, &queries, compute,
                                );
                                stats.push((source, idf));
                                Some(Some(stats.len() - 1))
                            }
                            None => None,
                        }
                    } else {
                        Some(None)
                    };
                    if let Some(source) = source {
                        for (i, built) in live_mem {
                            units.push((
                                Unit::Block {
                                    chunk: i,
                                    rank: mem_rank,
                                    built,
                                    all_live: false,
                                },
                                source,
                            ));
                        }
                    }
                }
            }
            let per_leaf = queries.len().div_ceil(compute.threads().max(1)).max(1);
            let mut leaves: Vec<RefLeaf> = Vec::new();
            for (unit, source) in units {
                for start in (0..queries.len()).step_by(per_leaf) {
                    leaves.push(RefLeaf {
                        unit,
                        source,
                        queries: start..(start + per_leaf).min(queries.len()),
                        tops: Vec::new(),
                    });
                }
            }
            let chunks_ref = &chunks;
            let stats_ref = &stats;
            compute.for_each(&mut leaves, |leaf| {
                leaf.tops = leaf
                    .queries
                    .clone()
                    .map(|_| TopK::new(metric, take))
                    .collect();
                let rows = match &leaf.unit {
                    Unit::Block { chunk, .. } => chunks_ref[*chunk].live.len,
                    Unit::MemoryFallback { locations, .. } => locations.len(),
                };
                let mut scratch = sparse_index::Scratch::with_rows(rows);
                for (q, top) in leaf.queries.clone().zip(leaf.tops.iter_mut()) {
                    let source = leaf.source.map(|source| {
                        let (source, idf) = &stats_ref[source];
                        (source, idf[q].as_slice())
                    });
                    match &leaf.unit {
                        Unit::Block {
                            chunk, rank, built, ..
                        } => {
                            let i = *chunk;
                            let rank = *rank;
                            let chunk = &chunks_ref[i];
                            score_sparse_unit(
                                built,
                                &queries[q],
                                source,
                                |row| chunk.live.get(row as usize),
                                |row| {
                                    let row = row as usize;
                                    let order = row_order(chunk, row);
                                    (
                                        rank,
                                        RowRef {
                                            order,
                                            chunk: i,
                                            row,
                                        },
                                    )
                                },
                                &mut scratch,
                                top,
                            );
                        }
                        Unit::MemoryFallback {
                            rank,
                            locations,
                            built,
                        } => score_sparse_unit(
                            built,
                            &queries[q],
                            source,
                            |_| true,
                            |index| {
                                let (i, row) = locations[index as usize];
                                let order = row_order(&chunks_ref[i], row);
                                (
                                    *rank,
                                    RowRef {
                                        order,
                                        chunk: i,
                                        row,
                                    },
                                )
                            },
                            &mut scratch,
                            top,
                        ),
                    }
                }
                leaf.tops.iter_mut().for_each(TopK::shrink);
            });
            for leaf in leaves {
                for (top, part) in tops[leaf.queries].iter_mut().zip(leaf.tops) {
                    top.absorb(part);
                }
            }
            return Ok(tops);
        }
        #[cfg(not(test))]
        let _ = force_taat;

        // BM25 路径（0049）：唯一维度预解析、去重并行 IDF、块级上界排序、防长尾工作量切分、
        // 组 0 热阈值种子与共享单调原子阈值。
        if let Some((_, (k1, b))) = bm25 {
            struct Bm25Unit<'a> {
                unit: Unit<'a>,
                source: usize,
            }
            enum Bm25SourceKind<'a> {
                Segment {
                    unit_range: std::ops::Range<usize>,
                    /// 同 segment 内因过滤/删除全死的块，仍须计入 segment df 以对齐 3.x。
                    dead_blocks: Vec<&'a Postings>,
                },
                MemtableCached {
                    unit_range: std::ops::Range<usize>,
                },
            }
            let mut bm25_sources: Vec<sparse_index::Bm25Source> = Vec::new();
            let mut source_kinds: Vec<Bm25SourceKind<'_>> = Vec::new();
            let mut units: Vec<Bm25Unit<'_>> = Vec::new();

            for range in &segments {
                if !range.clone().any(|i| chunks[i].live.any_live()) {
                    continue;
                }
                let blocks: Vec<&Postings> = range
                    .clone()
                    .filter_map(|i| postings[i].as_deref())
                    .collect();
                let Some(source) = sparse_index::Bm25Source::new(&blocks, k1, b) else {
                    continue;
                };
                let si = bm25_sources.len();
                bm25_sources.push(source);
                let live_start = units.len();
                let mut dead_blocks = Vec::new();
                for i in range.clone() {
                    if let Some(built) = postings[i].as_deref() {
                        if chunks[i].live.any_live() {
                            units.push(Bm25Unit {
                                unit: Unit::Block {
                                    chunk: i,
                                    rank: chunks[i].source_rank,
                                    built,
                                    all_live: chunks[i].live.all_live(),
                                },
                                source: si,
                            });
                        } else {
                            dead_blocks.push(built);
                        }
                    }
                }
                source_kinds.push(Bm25SourceKind::Segment {
                    unit_range: live_start..units.len(),
                    dead_blocks,
                });
            }
            if let Some((rank, locations, built)) = &memory_fallback {
                if !locations.is_empty()
                    && let Some(source) = sparse_index::Bm25Source::new(&[built], k1, b)
                {
                    let si = bm25_sources.len();
                    bm25_sources.push(source);
                    let start = units.len();
                    units.push(Bm25Unit {
                        unit: Unit::MemoryFallback {
                            rank: *rank,
                            locations,
                            built,
                        },
                        source: si,
                    });
                    source_kinds.push(Bm25SourceKind::Segment {
                        unit_range: start..units.len(),
                        dead_blocks: Vec::new(),
                    });
                }
            } else if !mem_active.is_empty() {
                let mem_rank = chunks[memtable[0].start].source_rank;
                let live_mem: Vec<(usize, &Postings)> = mem_active
                    .iter()
                    .filter_map(|&i| {
                        chunks[i]
                            .live
                            .any_live()
                            .then(|| postings[i].as_deref().map(|built| (i, built)))
                            .flatten()
                    })
                    .collect();
                if !live_mem.is_empty() {
                    let n: usize = live_mem
                        .iter()
                        .map(|&(i, _)| chunks[i].live.count_live())
                        .sum();
                    let total: f64 = live_mem
                        .iter()
                        .map(|&(i, built)| built.bm25_masked_total(&chunks[i].live))
                        .sum();
                    if let Some(source) = sparse_index::Bm25Source::from_totals(n, total, k1, b) {
                        let si = bm25_sources.len();
                        bm25_sources.push(source);
                        let start = units.len();
                        for (i, built) in live_mem {
                            let all_live = chunks[i].live.all_live()
                                || built.included() == Some(&chunks[i].live);
                            units.push(Bm25Unit {
                                unit: Unit::Block {
                                    chunk: i,
                                    rank: mem_rank,
                                    built,
                                    all_live,
                                },
                                source: si,
                            });
                        }
                        source_kinds.push(Bm25SourceKind::MemtableCached {
                            unit_range: start..units.len(),
                        });
                    }
                }
            }
            if units.is_empty() {
                return Ok(tops);
            }

            // 1. 去重查询词项。
            let mut unique_dims: Vec<u32> = Vec::new();
            let mut dim_to_unique: HashMap<u32, usize> = HashMap::new();
            let q_unique_idx: Vec<Vec<usize>> = queries
                .iter()
                .map(|q| {
                    q.iter()
                        .map(|&(dim, _)| {
                            *dim_to_unique.entry(dim).or_insert_with(|| {
                                let id = unique_dims.len();
                                unique_dims.push(dim);
                                id
                            })
                        })
                        .collect()
                })
                .collect();
            if unique_dims.is_empty() {
                return Ok(tops);
            }

            // 2. 一次性预解析每个打分单元上所有唯一维度的倒排槽位。
            let threads = compute.threads().max(1);
            let n_units = units.len();
            let n_unique = unique_dims.len();
            let mut unit_lists: Vec<Vec<u32>> = vec![Vec::new(); n_units];
            if n_units > 1 && n_units.saturating_mul(n_unique) >= 256 && threads > 1 {
                let mut tasks: Vec<(usize, Vec<u32>)> =
                    (0..n_units).map(|ui| (ui, Vec::new())).collect();
                let units_ref = &units;
                let unique_ref = &unique_dims;
                compute.for_each(&mut tasks, |(ui, out)| {
                    let built = units_ref[*ui].unit.built();
                    *out = unique_ref.iter().map(|&dim| built.find(dim)).collect();
                });
                for (ui, list) in tasks {
                    unit_lists[ui] = list;
                }
            } else {
                for (ui, u) in units.iter().enumerate() {
                    let built = u.unit.built();
                    unit_lists[ui] = unique_dims.iter().map(|&dim| built.find(dim)).collect();
                }
            }

            // 3. 复用 `unit_lists` 计算各 BM25 数据源的去重 IDF。
            let mut source_unique_idf: Vec<Vec<Option<f32>>> =
                Vec::with_capacity(bm25_sources.len());
            for (source, kind) in bm25_sources.iter().zip(&source_kinds) {
                match kind {
                    Bm25SourceKind::Segment {
                        unit_range,
                        dead_blocks,
                    } => {
                        let mut dfs = vec![0usize; n_unique];
                        for ui in unit_range.clone() {
                            let built = units[ui].unit.built();
                            let lists = &unit_lists[ui];
                            for (d, &idx) in lists.iter().enumerate() {
                                dfs[d] += built.list_len_by_index(idx);
                            }
                        }
                        if !dead_blocks.is_empty() {
                            if n_unique > 1
                                && n_unique.saturating_mul(dead_blocks.len()) >= 256
                                && threads > 1
                            {
                                let mut dead_dfs: Vec<(usize, usize)> =
                                    (0..n_unique).map(|d| (d, 0)).collect();
                                let unique_ref = &unique_dims;
                                compute.for_each(&mut dead_dfs, |(d, df)| {
                                    let dim = unique_ref[*d];
                                    *df = dead_blocks.iter().map(|b| b.term_df(dim, None)).sum();
                                });
                                for (d, df) in dead_dfs {
                                    dfs[d] += df;
                                }
                            } else {
                                for (d, &dim) in unique_dims.iter().enumerate() {
                                    dfs[d] += dead_blocks
                                        .iter()
                                        .map(|b| b.term_df(dim, None))
                                        .sum::<usize>();
                                }
                            }
                        }
                        source_unique_idf
                            .push(dfs.into_iter().map(|df| source.idf_from_df(df)).collect());
                    }
                    Bm25SourceKind::MemtableCached { unit_range } => {
                        let masks: Vec<(usize, Option<&SourceBits>)> = unit_range
                            .clone()
                            .map(|ui| {
                                let filter = match units[ui].unit {
                                    Unit::Block {
                                        chunk,
                                        all_live: false,
                                        ..
                                    } => Some(&chunks[chunk].live),
                                    _ => None,
                                };
                                (ui, filter)
                            })
                            .collect();
                        let mut term_dfs: Vec<(usize, usize)> =
                            (0..n_unique).map(|d| (d, 0)).collect();
                        if n_unique > 1 && threads > 1 {
                            let units_ref = &units;
                            let lists_ref = &unit_lists;
                            compute.for_each(&mut term_dfs, |(d, df)| {
                                let d = *d;
                                *df = masks
                                    .iter()
                                    .map(|&(ui, mask)| {
                                        units_ref[ui]
                                            .unit
                                            .built()
                                            .term_df_by_index(lists_ref[ui][d], mask)
                                    })
                                    .sum();
                            });
                        } else {
                            for (d, df) in &mut term_dfs {
                                let d = *d;
                                *df = masks
                                    .iter()
                                    .map(|&(ui, mask)| {
                                        units[ui]
                                            .unit
                                            .built()
                                            .term_df_by_index(unit_lists[ui][d], mask)
                                    })
                                    .sum();
                            }
                        }
                        source_unique_idf.push(
                            term_dfs
                                .into_iter()
                                .map(|(_, df)| source.idf_from_df(df))
                                .collect(),
                        );
                    }
                }
            }
            let source_query_idf: Vec<Vec<Vec<Option<f32>>>> = source_unique_idf
                .iter()
                .map(|u_idf| {
                    q_unique_idx
                        .iter()
                        .map(|q_idx| q_idx.iter().map(|&d| u_idf[d]).collect())
                        .collect()
                })
                .collect();

            // 4. 单遍计算每条查询各块的上界与工作量估计；全部上界已知时按上界降序排列。
            type Bm25UnitUb = (usize, Option<f64>);
            type Bm25Group = Vec<Bm25UnitUb>;
            let nq = queries.len();
            let mut q_units: Vec<Bm25Group> = Vec::with_capacity(nq);
            let mut q_sorted: Vec<bool> = Vec::with_capacity(nq);
            let mut q_est: Vec<usize> = Vec::with_capacity(nq);
            let mut q_list_buf: Vec<u32> = Vec::new();
            for q in 0..nq {
                let mut ord: Bm25Group = Vec::with_capacity(n_units);
                let mut est = 0usize;
                let mut all_known = true;
                for ui in 0..n_units {
                    let si = units[ui].source;
                    q_list_buf.clear();
                    q_list_buf.extend(q_unique_idx[q].iter().map(|&d| unit_lists[ui][d]));
                    let (ub, postings_cnt) = units[ui].unit.built().bm25_block_ub(
                        &bm25_sources[si],
                        &source_query_idf[si][q],
                        &queries[q],
                        &q_list_buf,
                    );
                    if postings_cnt == 0 {
                        continue;
                    }
                    est = est.saturating_add(postings_cnt);
                    if ub.is_none() {
                        all_known = false;
                    }
                    ord.push((ui, ub));
                }
                if all_known && ord.len() > 1 {
                    ord.sort_unstable_by(|a, b| {
                        b.1.unwrap_or(0.0)
                            .total_cmp(&a.1.unwrap_or(0.0))
                            .then_with(|| a.0.cmp(&b.0))
                    });
                }
                q_units.push(ord);
                q_sorted.push(all_known);
                q_est.push(est);
            }

            // 5. 防长尾工作量切分与组 0 单块热阈值布局。
            let total_est: usize = q_est.iter().copied().fold(0usize, usize::saturating_add);
            let target_leaves = (threads * 8).max(nq);
            let mut q_groups: Vec<Vec<Bm25Group>> = Vec::with_capacity(nq);
            let mut max_g = 0usize;
            for q in 0..nq {
                let ord = std::mem::take(&mut q_units[q]);
                if ord.is_empty() {
                    q_groups.push(Vec::new());
                    continue;
                }
                let g_cnt = if threads == 1 || ord.len() <= 1 {
                    1
                } else {
                    let max_groups_per_q = if nq == 1 {
                        (threads * 2).min(ord.len())
                    } else {
                        threads.min(ord.len())
                    };
                    let est = q_est[q];
                    let prop = if total_est > 0 {
                        let num = (est as u128) * (target_leaves as u128);
                        usize::try_from(num.div_ceil(total_est as u128)).unwrap_or(max_groups_per_q)
                    } else {
                        1
                    };
                    let min_g = if nq == 1 {
                        max_groups_per_q
                    } else if nq <= threads * 4
                        && max_groups_per_q >= 2
                        && est >= 16_384
                        && ord.len() >= 8
                    {
                        (threads / 2).clamp(2, max_groups_per_q)
                    } else {
                        1
                    };
                    prop.max(min_g).clamp(1, max_groups_per_q)
                };
                let mut groups: Vec<Bm25Group> = (0..g_cnt).map(|_| Vec::new()).collect();
                if g_cnt >= 2 && ord.len() > g_cnt {
                    // 组 0 单独放 1 个最高上界块，其余块交错分入组 1..g_cnt（每组保持上界降序）。
                    groups[0].push(ord[0]);
                    let rem_groups = g_cnt - 1;
                    for (pos, &item) in ord[1..].iter().enumerate() {
                        groups[1 + (pos % rem_groups)].push(item);
                    }
                } else {
                    for (pos, &item) in ord.iter().enumerate() {
                        groups[pos % g_cnt].push(item);
                    }
                }
                max_g = max_g.max(groups.len());
                q_groups.push(groups);
            }

            // 6. 共享单调原子阈值、组 0 预热与组号外层并行执行。
            use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
            let shared_thresholds: Vec<AtomicU32> = (0..nq).map(|_| AtomicU32::new(0)).collect();
            let chunks_ref = &chunks;
            let units_ref = &units;
            let bm25_sources_ref = &bm25_sources;
            let source_query_idf_ref = &source_query_idf;
            let q_unique_idx_ref = &q_unique_idx;
            let unit_lists_ref = &unit_lists;
            let queries_ref = &queries;
            let shared_ref = &shared_thresholds;

            let run_bm25_group = |q: usize,
                                  sorted: bool,
                                  items: &[(usize, Option<f64>)],
                                  scratch: &mut sparse_index::Scratch,
                                  list_buf: &mut Vec<u32>,
                                  top: &mut TopK| {
                let query = &queries_ref[q];
                let q_len = query.len();
                let q_u = &q_unique_idx_ref[q];
                let shared = &shared_ref[q];
                let mut local_t = top.current_prune_threshold();
                let mut shared_t = f32::from_bits(shared.load(AtomicOrdering::Relaxed));
                let mut cur_t = local_t.max(shared_t);
                for &(ui, ub_opt) in items {
                    let fresh_shared = f32::from_bits(shared.load(AtomicOrdering::Relaxed));
                    if fresh_shared > shared_t {
                        shared_t = fresh_shared;
                        if shared_t > cur_t {
                            cur_t = shared_t;
                        }
                    }
                    if let Some(ub) = ub_opt
                        && sparse_index::upper_bound_below(ub, cur_t, q_len)
                    {
                        if sorted {
                            break;
                        }
                        continue;
                    }
                    let u = &units_ref[ui];
                    let si = u.source;
                    let source = &bm25_sources_ref[si];
                    let idf = &source_query_idf_ref[si][q];
                    list_buf.clear();
                    list_buf.extend(q_u.iter().map(|&d| unit_lists_ref[ui][d]));
                    match u.unit {
                        Unit::Block {
                            chunk,
                            rank,
                            built,
                            all_live,
                        } => {
                            let chunk_ref = &chunks_ref[chunk];
                            sparse_index::score_bm25_fast(
                                built,
                                source,
                                idf,
                                query,
                                list_buf,
                                all_live,
                                |row| chunk_ref.live.get(row as usize),
                                cur_t,
                                scratch,
                                |row, score| {
                                    let dist = -(score.exact as f32);
                                    if top.push(dist, || {
                                        let row_u = row as usize;
                                        let order = row_order(chunk_ref, row_u);
                                        RankedRow::sparse(
                                            rank,
                                            score,
                                            RowRef {
                                                order,
                                                chunk,
                                                row: row_u,
                                            },
                                        )
                                    }) {
                                        let next_local = top.tighten_prune_threshold(cur_t <= 0.0);
                                        if next_local > local_t {
                                            local_t = next_local;
                                            if local_t > cur_t {
                                                cur_t = local_t;
                                                if cur_t > shared_t
                                                    && cur_t > 0.0
                                                    && cur_t.is_finite()
                                                {
                                                    let prev = f32::from_bits(shared.fetch_max(
                                                        cur_t.to_bits(),
                                                        AtomicOrdering::Relaxed,
                                                    ));
                                                    shared_t = cur_t.max(prev);
                                                    if shared_t > cur_t {
                                                        cur_t = shared_t;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    cur_t
                                },
                            );
                        }
                        Unit::MemoryFallback {
                            rank,
                            locations,
                            built,
                        } => {
                            sparse_index::score_bm25_fast(
                                built,
                                source,
                                idf,
                                query,
                                list_buf,
                                true,
                                |_| true,
                                cur_t,
                                scratch,
                                |index, score| {
                                    let dist = -(score.exact as f32);
                                    if top.push(dist, || {
                                        let (chunk, row_u) = locations[index as usize];
                                        let order = row_order(&chunks_ref[chunk], row_u);
                                        RankedRow::sparse(
                                            rank,
                                            score,
                                            RowRef {
                                                order,
                                                chunk,
                                                row: row_u,
                                            },
                                        )
                                    }) {
                                        let next_local = top.tighten_prune_threshold(cur_t <= 0.0);
                                        if next_local > local_t {
                                            local_t = next_local;
                                            if local_t > cur_t {
                                                cur_t = local_t;
                                                if cur_t > shared_t
                                                    && cur_t > 0.0
                                                    && cur_t.is_finite()
                                                {
                                                    let prev = f32::from_bits(shared.fetch_max(
                                                        cur_t.to_bits(),
                                                        AtomicOrdering::Relaxed,
                                                    ));
                                                    shared_t = cur_t.max(prev);
                                                    if shared_t > cur_t {
                                                        cur_t = shared_t;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    cur_t
                                },
                            );
                        }
                    }
                }
                top.shrink();
                let final_local = top.current_prune_threshold();
                if final_local > shared_t && final_local > 0.0 && final_local.is_finite() {
                    shared.fetch_max(final_local.to_bits(), AtomicOrdering::Relaxed);
                }
            };

            let mut seed_done = vec![false; nq];
            if nq <= 2 && n_units >= 4 && threads > 1 {
                let mut seed_scratch = sparse_index::Scratch::default();
                let mut seed_list_buf = Vec::new();
                for q in 0..nq {
                    if q_groups[q].len() >= 2 && q_groups[q][0].len() == 1 {
                        let items = std::mem::take(&mut q_groups[q][0]);
                        run_bm25_group(
                            q,
                            q_sorted[q],
                            &items,
                            &mut seed_scratch,
                            &mut seed_list_buf,
                            &mut tops[q],
                        );
                        seed_done[q] = true;
                    }
                }
            }

            struct Bm25Leaf {
                q: usize,
                items: Vec<(usize, Option<f64>)>,
                top: TopK,
            }
            let mut leaves: Vec<Bm25Leaf> = Vec::new();
            for g in 0..max_g {
                for q in 0..nq {
                    if g == 0 && seed_done[q] {
                        continue;
                    }
                    if g < q_groups[q].len() && !q_groups[q][g].is_empty() {
                        leaves.push(Bm25Leaf {
                            q,
                            items: std::mem::take(&mut q_groups[q][g]),
                            top: TopK::new(metric, take),
                        });
                    }
                }
            }
            if !leaves.is_empty() {
                let q_sorted_ref = &q_sorted;
                compute.for_each(&mut leaves, |leaf| {
                    let mut scratch = sparse_index::Scratch::default();
                    let mut list_buf = Vec::new();
                    run_bm25_group(
                        leaf.q,
                        q_sorted_ref[leaf.q],
                        &leaf.items,
                        &mut scratch,
                        &mut list_buf,
                        &mut leaf.top,
                    );
                });
                for leaf in leaves {
                    tops[leaf.q].absorb(leaf.top);
                }
            }
            return Ok(tops);
        }

        // 普通稀疏 IP 路径（0049）：保持原 `(unit, query_slice)` 叶子切分以保留块级 L2/L3 局部性，
        // 仅接入全存活快路径（含 MemTable `built.included() == Some(&chunk.live)`）与 `TopK::push` 非 NaN 快检。
        struct IpLeaf<'a> {
            unit: Unit<'a>,
            queries: std::ops::Range<usize>,
            tops: Vec<TopK>,
        }
        let mut units: Vec<Unit> = Vec::new();
        for range in &segments {
            if !range.clone().any(|i| chunks[i].live.any_live()) {
                continue;
            }
            for i in range.clone() {
                if let Some(built) = postings[i].as_deref()
                    && chunks[i].live.any_live()
                {
                    units.push(Unit::Block {
                        chunk: i,
                        rank: chunks[i].source_rank,
                        built,
                        all_live: chunks[i].live.all_live(),
                    });
                }
            }
        }
        if let Some((rank, locations, built)) = &memory_fallback {
            if !locations.is_empty() {
                units.push(Unit::MemoryFallback {
                    rank: *rank,
                    locations,
                    built,
                });
            }
        } else if !mem_active.is_empty() {
            let mem_rank = chunks[memtable[0].start].source_rank;
            for &i in &mem_active {
                if chunks[i].live.any_live()
                    && let Some(built) = postings[i].as_deref()
                {
                    let all_live =
                        chunks[i].live.all_live() || built.included() == Some(&chunks[i].live);
                    units.push(Unit::Block {
                        chunk: i,
                        rank: mem_rank,
                        built,
                        all_live,
                    });
                }
            }
        }
        let per_leaf = queries.len().div_ceil(compute.threads().max(1)).max(1);
        let mut leaves: Vec<IpLeaf> = Vec::new();
        for unit in units {
            for start in (0..queries.len()).step_by(per_leaf) {
                leaves.push(IpLeaf {
                    unit,
                    queries: start..(start + per_leaf).min(queries.len()),
                    tops: Vec::new(),
                });
            }
        }
        let chunks_ref = &chunks;
        compute.for_each(&mut leaves, |leaf| {
            leaf.tops = leaf
                .queries
                .clone()
                .map(|_| TopK::new(metric, take))
                .collect();
            let rows = match &leaf.unit {
                Unit::Block { chunk, .. } => chunks_ref[*chunk].live.len,
                Unit::MemoryFallback { locations, .. } => locations.len(),
            };
            let mut scratch = sparse_index::Scratch::with_rows(rows);
            for (q, top) in leaf.queries.clone().zip(leaf.tops.iter_mut()) {
                match &leaf.unit {
                    Unit::Block {
                        chunk,
                        rank,
                        built,
                        all_live,
                    } => {
                        let i = *chunk;
                        let rank = *rank;
                        let all_live = *all_live;
                        let chunk = &chunks_ref[i];
                        sparse_index::score_ip(
                            built,
                            &queries[q],
                            rows,
                            all_live,
                            |row| chunk.live.get(row as usize),
                            &mut scratch,
                            |row, score| {
                                top.push(score.exact as f32, || {
                                    let row = row as usize;
                                    let order = row_order(chunk, row);
                                    RankedRow::sparse(
                                        rank,
                                        score,
                                        RowRef {
                                            order,
                                            chunk: i,
                                            row,
                                        },
                                    )
                                });
                            },
                        );
                    }
                    Unit::MemoryFallback {
                        rank,
                        locations,
                        built,
                    } => sparse_index::score_ip(
                        built,
                        &queries[q],
                        rows,
                        true,
                        |_| true,
                        &mut scratch,
                        |index, score| {
                            top.push(score.exact as f32, || {
                                let (i, row) = locations[index as usize];
                                let order = row_order(&chunks_ref[i], row);
                                RankedRow::sparse(
                                    *rank,
                                    score,
                                    RowRef {
                                        order,
                                        chunk: i,
                                        row,
                                    },
                                )
                            });
                        },
                    ),
                }
            }
            leaf.tops.iter_mut().for_each(TopK::shrink);
        });
        for leaf in leaves {
            for (top, part) in tops[leaf.queries].iter_mut().zip(leaf.tops) {
                top.absorb(part);
            }
        }
        Ok(tops)
    }

    /// 3.x `create_sparse_index`：k1 / b 只取索引定义的 `params`（build params），缺省 1.5 / 0.75；检索请求里的
    /// 同名参数只校验、不参与打分。定义已由 `check_sparse_config` 校验过。
    fn bm25_tuning(&self, field: &str) -> Result<(f64, f64)> {
        let params = self
            .indexes
            .iter()
            .find(|spec| spec.field_name == field)
            .map(|spec| &spec.params);
        let get = |name: &str, default: f64| {
            params
                .and_then(|p| p.get(name))
                .map_or(Ok(default), |value| PyVal::from_json(value).to_float())
        };
        Ok((get("bm25_k1", 1.5)?, get("bm25_b", 0.75)?))
    }

    fn strip(&self, rows: &mut Rows, names: &[&str]) {
        strip_rows(&self.schema, rows, names, None);
    }

    fn rank_in_blocks(
        &self,
        req: SearchRequest,
        compute: &Compute,
        blocking: Blocking,
        filter: FilterContext<'_>,
    ) -> Result<Ranking> {
        let FilterContext {
            expr,
            range,
            group,
            timezone,
            boost,
        } = filter;
        let projection = Projection::new(&self.schema, &req.output_fields, ApiKind::Search);
        // 3.x：没有查询向量时在一切检查之前返回空结果。
        if matches!(&req.vectors, QueryVectors::Dense(v) if v.is_empty())
            || matches!(&req.vectors, QueryVectors::Sparse(v) if v.is_empty())
            || matches!(&req.vectors, QueryVectors::Text(v) if v.is_empty())
        {
            return Ok(Ranking {
                projection,
                metric: None,
                queries: Vec::new(),
                boosted: false,
            });
        }
        self.require_loaded()?;
        let group_pos = group
            .map(|g| self.resolve_group_field(&g.field))
            .transpose()?;
        let field_pos =
            resolve_anns_field(&self.schema, self.vector_pos, req.anns_field.as_deref())?;
        let field = &self.schema.fields[field_pos];
        let metric = resolve_field_metric(&self.indexes, field, req.metric_type.as_deref())?;
        let range = range.filter(|r| r.radius.is_some() || r.range_filter.is_some());
        let end = req.limit.saturating_add(req.offset);
        // 3.x 只在有限近邻窗口内做范围过滤，不能在扫描时提前筛掉范围外候选。
        let take = match (boost, group) {
            (Some(_), _) => crate::rerank::window::search_boost(
                i64::try_from(end).unwrap_or(i64::MAX),
                group.map(|g| g.size),
                range.is_some(),
            ),
            (None, Some(g)) => group_window(end, g.size, range.is_some()),
            (None, None) if range.is_some() => end.saturating_mul(5),
            (None, None) => end,
        };
        let tops = if field.data_type.is_sparse_vector() {
            self.rank_sparse(&req, compute, field_pos, expr, timezone, take)?
        } else {
            let vectors = match &req.vectors {
                QueryVectors::Dense(v) => v,
                // 3.x `_maybe_embed_queries`：字段上没有 TEXT_EMBEDDING function（M1 不支持 function）。
                QueryVectors::Text(_) => {
                    return Err(EngineError::schema(format!(
                        "Text query on field {} requires a TEXT_EMBEDDING function targeting that field",
                        py_repr(&field.name)
                    )));
                }
                // 3.x 把稀疏向量（dict）交给 numpy 转成稠密数组时的 TypeError。
                QueryVectors::Sparse(_) => {
                    return Err(EngineError::invalid(
                        "float() argument must be a string or a real number, not 'dict'",
                    ));
                }
            };
            let predicate = if expr.is_empty() {
                None
            } else {
                Some(crate::filter::Predicate::from_parsed(
                    &crate::filter::ParsedFilter::parse_with(expr, timezone)?,
                    &self.schema,
                )?)
            };
            // 3.x 编译过滤后才处理 topk<=0，但此时不会进入数据求值或数值转换。
            let chunks = if take > 0 {
                self.filtered_chunks_compiled(predicate.as_ref(), Filtering::service(compute))?
            } else {
                std::borrow::Cow::Borrowed(self.chunks.as_slice())
            };
            let dim = field_dim(field);
            // 3.x 不校验，维度不符时报 numpy 的原始错误，空 collection 上反而成功（0004「决策」）。
            for v in vectors {
                if v.len() != dim {
                    return Err(EngineError::invalid(format!(
                        "query vector has dim {}, but field {} expects dim {dim}",
                        v.len(),
                        py_repr(&field.name)
                    )));
                }
            }
            let norm_slot = NormSlot {
                ordinal: self.schema.vector_ordinal(field_pos),
                stride: self.schema.vector_count(),
            };
            let queries: Vec<flat::Query> = vectors
                .iter()
                .map(|v| flat::Query::new(metric, v))
                .collect();
            let mut tops: Vec<TopK> = queries.iter().map(|_| TopK::new(metric, take)).collect();
            let plan = if take > 0 {
                graph_plan(
                    &self.indexes,
                    &chunks,
                    field,
                    field_pos,
                    norm_slot.stride,
                    metric,
                    &req.params,
                    take,
                )
            } else {
                GraphPlan::default()
            };
            let rows_per_block = match blocking {
                Blocking::Auto(base) => {
                    let scanned = chunks
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| !plan.excluded.get(*i).copied().unwrap_or(false))
                        .map(|(_, c)| c.live.len)
                        .sum();
                    even_blocks(
                        scanned,
                        scoped_rows_per_block(
                            base,
                            take,
                            scanned,
                            compute.threads(),
                            queries.len(),
                        ),
                    )
                }
                #[cfg(test)]
                Blocking::Fixed(rows) => rows,
            };
            let blocks = row_blocks(&chunks, rows_per_block, &plan.excluded);
            if take > 0 && !blocks.is_empty() {
                let scanned: usize = blocks.iter().flatten().map(|seg| seg.rows.len()).sum();
                let most = match blocking {
                    Blocking::Auto(_) => max_wave_groups(compute.threads(), scanned, dim),
                    // 测试规模的集合按工作量算不会分波，取下限才覆盖得到多波与末波的余数。
                    #[cfg(test)]
                    Blocking::Fixed(_) => MIN_WAVE_GROUPS,
                };
                let per_wave =
                    flat::BATCH * groups_per_wave(compute.threads(), blocks.len(), take, most);
                for wave in (0..queries.len()).step_by(per_wave) {
                    let wave = wave..queries.len().min(wave + per_wave);
                    let mut leaves: Vec<Leaf> =
                        wave_slices(wave.clone(), compute.threads(), blocks.len())
                            .flat_map(|slice| {
                                blocks.iter().map(move |block| Leaf {
                                    queries: slice.clone(),
                                    block,
                                    tops: Vec::new(),
                                })
                            })
                            .collect();
                    compute.for_each(&mut leaves, |leaf| {
                        let queries = &queries[leaf.queries.clone()];
                        leaf.tops = queries.iter().map(|_| TopK::new(metric, take)).collect();
                        scan(
                            &chunks,
                            leaf.block,
                            field_pos,
                            norm_slot,
                            queries,
                            &mut leaf.tops,
                        );
                        leaf.tops.iter_mut().for_each(TopK::shrink);
                    });
                    merge_leaves(
                        compute,
                        &mut tops[wave.clone()],
                        wave.start,
                        leaves,
                        blocks.len(),
                        take,
                    );
                }
            }
            if !plan.segments.is_empty() {
                search_graphs(
                    &chunks, &plan, field_pos, norm_slot, &queries, take, compute, &mut tops,
                );
            }
            settle_all(compute, &mut tops, take);
            tops
        };
        if let Some(plan) = boost {
            // 3.x 在范围过滤之后才构造 BoostOp：过滤表达式的错误晚于前面所有校验，没有候选也要报。
            let id_key_visible = dynamic_key_visible(&self.schema, &projection, ID_FIELD);
            let compiled = CompiledBoost::new(&plan.spec, metric, |expr| {
                crate::filter::RowFilter::compile(
                    &crate::filter::ParsedFilter::parse_with(expr, timezone)?,
                    &self.schema,
                    id_key_visible,
                )
            })?;
            let ranked = tops
                .into_iter()
                .map(|top| {
                    let mut ranked = top.finish();
                    if let Some(range) = range {
                        ranked.retain(|(score, _)| range.contains(metric, *score));
                        ranked.truncate(take);
                    }
                    ranked
                })
                .collect();
            let queries = self.boosted_hits(BoostInput {
                ranked,
                compiled,
                metric,
                projection: &projection,
                group: group.zip(group_pos),
                end,
                offset: req.offset,
                limit: req.limit,
                keep: plan.keep,
                chained: plan.chained,
            })?;
            return Ok(Ranking {
                projection,
                metric: Some(metric),
                queries,
                boosted: true,
            });
        }
        let queries = tops
            .into_iter()
            .map(|top| {
                let mut ranked = top.finish();
                if let Some(range) = range {
                    ranked.retain(|(score, _)| range.contains(metric, *score));
                    ranked.truncate(end);
                }
                let grouped: Vec<RowRef>;
                let kept: Vec<(f32, RowRef)> = match (group, group_pos) {
                    (Some(g), Some(pos)) => {
                        grouped = ranked.iter().map(|(_, r)| r.at).collect();
                        group_order(
                            &self.chunks,
                            &grouped,
                            pos,
                            g,
                            GroupWindow {
                                groups: end,
                                offset: req.offset,
                                limit: req.limit,
                                blank: false,
                            },
                        )
                        .into_iter()
                        .map(|i| (ranked[i].0, grouped[i]))
                        .collect()
                    }
                    _ => ranked
                        .get(req.offset..)
                        .unwrap_or(&[])
                        .iter()
                        .map(|(score, r)| (*score, r.at))
                        .collect(),
                };
                let refs: Vec<RowRef> = kept.iter().map(|(_, r)| *r).collect();
                let group_values = group_pos.map(|pos| self.group_column(&refs, pos));
                Ranked {
                    scores: kept.iter().map(|(s, _)| *s).collect(),
                    refs,
                    group_values,
                    public: None,
                    ids: None,
                }
            })
            .collect();
        Ok(Ranking {
            projection,
            metric: Some(metric),
            queries,
            boosted: false,
        })
    }

    fn group_column(&self, refs: &[RowRef], pos: usize) -> ColumnData {
        let mut column = ColumnData::empty(&self.schema.fields[pos]);
        for r in refs {
            column.push_row(&self.chunks[r.chunk].columns[pos], r.row);
        }
        column
    }

    /// boost 链（3.x `apply_boost_ranker` 之后的 `Collection.search`）：全部查询逐行 boost → 全部排序 →
    /// 分组、切 offset → 转成对外分数。各阶段都可能报错，先后要与 3.x 相同，所以分成几轮循环。
    fn boosted_hits(&self, input: BoostInput<'_>) -> Result<Vec<Ranked>> {
        let BoostInput {
            ranked,
            compiled,
            metric,
            projection,
            group,
            end,
            offset,
            limit,
            keep,
            chained,
        } = input;
        let schema_field = |name: &str| {
            self.schema
                .fields
                .iter()
                .position(|f| f.name == name && !f.is_primary)
        };
        let id_field = schema_field(ID_FIELD);
        let distance_field = schema_field(DISTANCE_FIELD);
        let id_key = dynamic_key_visible(&self.schema, projection, ID_FIELD);
        let distance_key = dynamic_key_visible(&self.schema, projection, DISTANCE_FIELD);
        // 同名字段盖掉虚拟值：schema 字段总在（boost 把全部非主键字段注入投影），动态键要在投影内。
        let overriding = |field: Option<usize>, key: Option<&str>, at: RowRef| -> Result<_> {
            let chunk = &self.chunks[at.chunk];
            if let Some(pos) = field {
                return PyVal::from_field(&self.schema.fields[pos], &chunk.columns[pos], at.row)
                    .map(Some);
            }
            Ok(key.and_then(|key| {
                chunk
                    .meta
                    .as_ref()
                    .and_then(|meta| meta[at.row].get(key))
                    .map(PyVal::from_json)
            }))
        };
        let mut queries = Vec::with_capacity(ranked.len());
        let mut any_id_override = false;
        for candidates in &ranked {
            let mut rows = Vec::with_capacity(candidates.len());
            for (index, (score, candidate)) in candidates.iter().enumerate() {
                let at = candidate.at;
                let chunk = &self.chunks[at.chunk];
                let id_value = overriding(id_field, id_key.then_some(ID_FIELD), at)?;
                any_id_override |= id_value.is_some();
                let mut row = boost::Row {
                    id: id_value.unwrap_or_else(|| {
                        match pk_at(&chunk.columns[self.pk_pos], at.row) {
                            Pk::Int64(i) => PyVal::Int(i),
                            Pk::VarChar(s) => PyVal::Str(s),
                        }
                    }),
                    distance: overriding(
                        distance_field,
                        distance_key.then_some(DISTANCE_FIELD),
                        at,
                    )?
                    .unwrap_or_else(|| PyVal::Float(f64::from(metric.internal(*score)))),
                    index,
                };
                compiled.apply(&mut row.distance, |filter| {
                    let meta = chunk.meta.as_ref().map(|meta| &meta[at.row]);
                    filter.matches(&chunk.columns, at.row, meta)
                })?;
                rows.push(row);
            }
            queries.push(rows);
        }
        let mut sorted = Vec::with_capacity(queries.len());
        for rows in queries {
            sorted.push(crate::rerank::try_sort_by(rows, &mut boost::sort_order)?);
        }
        let mut kept = Vec::with_capacity(sorted.len());
        for (mut rows, candidates) in sorted.into_iter().zip(&ranked) {
            let refs: Vec<RowRef> = rows.iter().map(|r| candidates[r.index].1.at).collect();
            let order: Vec<usize> = match group {
                Some((g, pos)) => {
                    // 同名字段已从 entity 剥掉：分组时取不到值，全部落入一个空值组（0026 第 7 节）。
                    let blank = !self.schema.fields[pos].is_primary
                        && matches!(g.field.as_str(), ID_FIELD | DISTANCE_FIELD);
                    group_order(
                        &self.chunks,
                        &refs,
                        pos,
                        g,
                        GroupWindow {
                            groups: end,
                            offset,
                            limit,
                            blank,
                        },
                    )
                }
                None => (offset..rows.len()).collect(),
            };
            let order: Vec<usize> = order.into_iter().take(keep).collect();
            let picked: Vec<RowRef> = order.iter().map(|&i| refs[i]).collect();
            let mut taken: Vec<Option<boost::Row>> = rows.drain(..).map(Some).collect();
            let rows: Vec<boost::Row> = order.iter().filter_map(|&i| taken[i].take()).collect();
            kept.push((rows, picked));
        }
        let mut public = Vec::with_capacity(kept.len());
        for (rows, _) in &kept {
            let mut scores = Vec::with_capacity(rows.len());
            for row in rows {
                scores.push(boost::public_score(&row.distance, metric, chained)?);
            }
            public.push(scores);
        }
        let hits = kept
            .into_iter()
            .zip(public)
            .map(|((rows, refs), public)| {
                let group_values = group.map(|(g, pos)| {
                    let field = &self.schema.fields[pos];
                    if !field.is_primary && matches!(g.field.as_str(), ID_FIELD | DISTANCE_FIELD) {
                        ColumnData::nulls(field, refs.len())
                    } else {
                        self.group_column(&refs, pos)
                    }
                });
                Ranked {
                    scores: public.iter().map(|s| *s as f32).collect(),
                    refs,
                    group_values,
                    public: Some(public),
                    ids: any_id_override.then(|| rows.into_iter().map(|r| r.id).collect()),
                }
            })
            .collect();
        Ok(hits)
    }

    fn filtered_chunks_parsed(
        &self,
        parsed: &crate::filter::ParsedFilter,
        filtering: Filtering<'_>,
    ) -> Result<std::borrow::Cow<'_, [Chunk]>> {
        let predicate = crate::filter::Predicate::from_parsed(parsed, &self.schema)?;
        // 只有空表达式可直接借用块表；通用布尔树也可能没有旧 Term。
        if parsed.is_empty() {
            return Ok(std::borrow::Cow::Borrowed(&self.chunks));
        }
        self.filtered_chunks_compiled(Some(&predicate), filtering)
    }

    fn filtered_chunks_compiled(
        &self,
        predicate: Option<&crate::filter::Predicate>,
        filtering: Filtering<'_>,
    ) -> Result<std::borrow::Cow<'_, [Chunk]>> {
        let Some(predicate) = predicate else {
            return Ok(std::borrow::Cow::Borrowed(&self.chunks));
        };
        Ok(std::borrow::Cow::Owned(filter_chunks(
            &self.chunks,
            predicate,
            filtering,
        )?))
    }

    pub fn count_filtered(&self, expr: &str) -> Result<usize> {
        self.require_loaded()?;
        self.count_filtered_parsed(&crate::filter::ParsedFilter::parse(expr)?)
    }

    /// 串行求值过滤；服务路径用 [`Self::count_filtered_parallel`]。
    pub fn count_filtered_parsed(&self, parsed: &crate::filter::ParsedFilter) -> Result<usize> {
        self.require_loaded()?;
        self.count_filtered_with(parsed, Filtering::Serial)
    }

    /// 与 [`Self::count_filtered_parsed`] 结果与报错相同，过滤经计算池并行（0045）。
    pub fn count_filtered_parallel(
        &self,
        parsed: &crate::filter::ParsedFilter,
        compute: &Compute,
    ) -> Result<usize> {
        self.require_loaded()?;
        self.count_filtered_with(parsed, Filtering::service(compute))
    }

    fn count_filtered_with(
        &self,
        parsed: &crate::filter::ParsedFilter,
        filtering: Filtering<'_>,
    ) -> Result<usize> {
        let chunks = self.filtered_chunks_parsed(parsed, filtering)?;
        Ok(chunks.iter().map(|chunk| chunk.live.count_live()).sum())
    }

    pub fn query(
        &self,
        expr: &str,
        output_fields: &[String],
        limit: Option<i64>,
        offset: i64,
    ) -> Result<QueryResult> {
        self.require_loaded()?;
        self.query_parsed(
            &crate::filter::ParsedFilter::parse(expr)?,
            output_fields,
            limit,
            offset,
        )
    }

    /// 串行求值过滤；服务路径用 [`Self::query_parallel`]。
    pub fn query_parsed(
        &self,
        parsed: &crate::filter::ParsedFilter,
        output_fields: &[String],
        limit: Option<i64>,
        offset: i64,
    ) -> Result<QueryResult> {
        self.require_loaded()?;
        self.query_loaded(
            parsed,
            output_fields,
            limit,
            offset,
            false,
            Filtering::Serial,
        )
    }

    /// 与 [`Self::query_parsed`] 结果与报错相同，过滤经计算池并行（0045）。
    pub fn query_parallel(
        &self,
        parsed: &crate::filter::ParsedFilter,
        output_fields: &[String],
        limit: Option<i64>,
        offset: i64,
        compute: &Compute,
    ) -> Result<QueryResult> {
        self.require_loaded()?;
        let filtering = Filtering::service(compute);
        self.query_loaded(parsed, output_fields, limit, offset, false, filtering)
    }

    /// iterator 每次请求在自己的读快照上按主键排序；跨请求续读条件由客户端提供。
    pub fn query_ordered_parsed(
        &self,
        parsed: &crate::filter::ParsedFilter,
        output_fields: &[String],
        limit: Option<i64>,
        offset: i64,
    ) -> Result<QueryResult> {
        self.require_loaded()?;
        self.query_loaded(
            parsed,
            output_fields,
            limit,
            offset,
            true,
            Filtering::Serial,
        )
    }

    /// 与 [`Self::query_ordered_parsed`] 结果与报错相同，过滤经计算池并行（0045）。
    pub fn query_ordered_parallel(
        &self,
        parsed: &crate::filter::ParsedFilter,
        output_fields: &[String],
        limit: Option<i64>,
        offset: i64,
        compute: &Compute,
    ) -> Result<QueryResult> {
        self.require_loaded()?;
        let filtering = Filtering::service(compute);
        self.query_loaded(parsed, output_fields, limit, offset, true, filtering)
    }

    /// Delete 不要求 load；只在自己的不可变视图上绕过 load 检查，不临时改动共享状态。
    pub(crate) fn query_for_delete(
        &self,
        parsed: &crate::filter::ParsedFilter,
        compute: &Compute,
    ) -> Result<Vec<Pk>> {
        if self.deleted {
            return Err(EngineError::CollectionNotFound(self.name.clone()));
        }
        if self.unusable {
            return Err(EngineError::Storage(
                "collection publication is poisoned".into(),
            ));
        }
        let pk = self.schema.fields[self.pk_pos].name.clone();
        let filtering = Filtering::service(compute);
        Ok(self
            .query_loaded(parsed, &[pk], None, 0, false, filtering)?
            .rows
            .pks)
    }

    fn query_loaded(
        &self,
        parsed: &crate::filter::ParsedFilter,
        output_fields: &[String],
        limit: Option<i64>,
        offset: i64,
        order_by_pk: bool,
        filtering: Filtering<'_>,
    ) -> Result<QueryResult> {
        let predicate = crate::filter::Predicate::from_parsed(parsed, &self.schema)?;
        let projection = Projection::new(&self.schema, output_fields, ApiKind::Query);
        // 3.x 在追加第一条后才判断 effective_limit，故 0 / 负 limit 也可能保留一条。
        let end = limit.map(|limit| {
            let end = (i128::from(offset) + i128::from(limit)).max(1);
            usize::try_from(end).unwrap_or(usize::MAX)
        });
        let is_presorted = end.is_some()
            && !order_by_pk
            && presorted(
                self.chunks
                    .iter()
                    .map(|c| (c.source_rank, c.generation, c.row_start, c.live.len)),
            );
        // 0050 支柱 3：预设序且整条谓词在所有有活行块上行独立、绝不报错时，先试探前 2 个有活行块，
        // 凑够 end 条即早停；凑不够时释放试探的 `_serial` 守卫，对其余块走常规（并行）过滤续收。
        if !parsed.is_empty()
            && is_presorted
            && let Some(end) = end
            && predicate.is_chunk_error_free_on(|col| source_json_safe(&self.chunks, col))
        {
            const PROBE_CHUNKS: usize = 2;
            let mut refs = Vec::with_capacity(end.min(1024));
            let mut next = 0_usize;
            {
                let _serial = match filtering {
                    Filtering::Parallel(compute, _) => Some(compute.serial_filter()),
                    Filtering::Serial => None,
                };
                let mut probed = 0_usize;
                'probe: for (index, chunk) in self.chunks.iter().enumerate() {
                    next = index + 1;
                    if !chunk.live.any_live() {
                        continue;
                    }
                    let mut single = [chunk.clone()];
                    filter_source(&mut single, &predicate)?;
                    for row in single[0].live.live_rows() {
                        refs.push(RowRef {
                            chunk: index,
                            row,
                            order: (single[0].row_start + row) as u64,
                        });
                        if refs.len() == end {
                            break 'probe;
                        }
                    }
                    probed += 1;
                    if probed == PROBE_CHUNKS {
                        break;
                    }
                }
            }
            if refs.len() == end || next == self.chunks.len() {
                return Ok(self.query_page(refs, offset, projection));
            }
            let tail = filter_chunks(&self.chunks[next..], &predicate, filtering)?;
            'tail: for (index, chunk) in tail.iter().enumerate() {
                for row in chunk.live.live_rows() {
                    refs.push(RowRef {
                        chunk: next + index,
                        row,
                        order: (chunk.row_start + row) as u64,
                    });
                    if refs.len() == end {
                        break 'tail;
                    }
                }
            }
            return Ok(self.query_page(refs, offset, projection));
        }
        let chunks = if parsed.is_empty() {
            std::borrow::Cow::Borrowed(self.chunks.as_slice())
        } else {
            self.filtered_chunks_compiled(Some(&predicate), filtering)?
        };
        let mut refs = Vec::new();
        if let Some(end) = end
            && is_presorted
        {
            // 收集顺序即排序结果：取够前 end 条就停，不为全部命中行建引用再排序（end ≥ 1）。
            refs.reserve(end.min(1024));
            'chunks: for (index, chunk) in chunks.iter().enumerate() {
                for row in chunk.live.live_rows() {
                    refs.push(RowRef {
                        chunk: index,
                        row,
                        order: (chunk.row_start + row) as u64,
                    });
                    if refs.len() == end {
                        break 'chunks;
                    }
                }
            }
            return Ok(self.query_page(refs, offset, projection));
        }
        for (index, chunk) in chunks.iter().enumerate() {
            for row in chunk.live.live_rows() {
                refs.push(RowRef {
                    chunk: index,
                    row,
                    order: if chunk.generation == 0 {
                        (chunk.row_start + row) as u64
                    } else {
                        chunk.orders[row]
                    },
                });
            }
        }
        if order_by_pk {
            refs.sort_unstable_by(|a, b| {
                match (
                    &chunks[a.chunk].columns[self.pk_pos],
                    &chunks[b.chunk].columns[self.pk_pos],
                ) {
                    (ColumnData::Int64(x), ColumnData::Int64(y)) => x[a.row].cmp(&y[b.row]),
                    (ColumnData::VarChar(x), ColumnData::VarChar(y)) => x[a.row].cmp(&y[b.row]),
                    // schema 与加载校验保证同一集合的主键为同一种非空 INT64 / VARCHAR。
                    _ => unreachable!("primary key columns must have the same supported type"),
                }
            });
        } else {
            refs.sort_by_key(|r| (chunks[r.chunk].source_rank, r.order));
        }
        if let Some(end) = end {
            refs.truncate(end);
        }
        Ok(self.query_page(refs, offset, projection))
    }

    /// 截断后的有序引用按 offset 取页并物化。
    fn query_page(&self, refs: Vec<RowRef>, offset: i64, projection: Projection) -> QueryResult {
        let start = if offset < 0 {
            usize::try_from((refs.len() as i128 + i128::from(offset)).max(0)).unwrap_or(0)
        } else {
            usize::try_from(offset)
                .unwrap_or(usize::MAX)
                .min(refs.len())
        };
        let rows = self.gather(&refs[start..], &projection);
        QueryResult { projection, rows }
    }

    /// 3.x `_require_loaded`：检索与按主键读取之前的 load 状态检查。
    pub fn require_loaded(&self) -> Result<()> {
        check_loaded(&self.name, self.load_state, self.deleted, self.unusable)
    }

    fn resolve_group_field(&self, name: &str) -> Result<usize> {
        let pos = self
            .schema
            .fields
            .iter()
            .position(|f| f.name == name)
            .ok_or_else(|| {
                EngineError::schema(format!(
                    "group_by_field {} not found in schema",
                    py_repr(name)
                ))
            })?;
        let data_type = self.schema.fields[pos].data_type;
        if !matches!(
            data_type,
            DataType::Int8
                | DataType::Int16
                | DataType::Int32
                | DataType::Int64
                | DataType::Bool
                | DataType::VarChar
        ) {
            return Err(EngineError::schema(format!(
                "group_by_field {} has type {} which is not supported for group_by",
                py_repr(name),
                data_type.name()
            )));
        }
        Ok(pos)
    }

    fn gather(&self, refs: &[RowRef], projection: &Projection) -> Rows {
        gather_rows(
            &self.schema,
            projection,
            refs.iter()
                .map(|r| (&self.chunks[r.chunk], r.row, self.pk_pos)),
        )
    }
}

/// 数据与有效位分离，使覆盖和删除无需复制向量、JSON 与动态字段。
#[derive(Debug, Clone)]
pub(crate) struct Chunk {
    pub(crate) data: Arc<ChunkData>,
    live: SourceBits,
    /// 指定分区的读快照中保留取快照时刻该块的全局有效位（只增加共享计数）；
    /// `Collection.chunks` 与非分区快照中为 None，此时 `live` 即全局有效位（0048）。
    global_live: Option<SourceBits>,
    generation: u64,
    source: SourceId,
    pub(crate) row_start: usize,
    source_rank: usize,
}

impl Chunk {
    /// 取快照时刻该块的全局有效位（在未修改的读快照块上调用）。
    fn global_live(&self) -> &SourceBits {
        self.global_live.as_ref().unwrap_or(&self.live)
    }

    pub(crate) fn is_live(&self, row: usize) -> bool {
        self.live.get(row)
    }

    pub(crate) fn live_rows(&self) -> usize {
        self.live.count_live()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ChunkData {
    /// 列式数据、`_seq` 与 `$meta`；活跃块与 `MemTable` 共享同一不可变 `Arc<DecodedData>`（0051）。
    pub(crate) decoded: Arc<DecodedData>,
    /// 已提交块的范数是源的连续范数缓冲区上的一段，与向量列同样（0047「同源向量连续存放」）。
    pub(crate) norms: FloatBuf,
    orders: Vec<u64>,
    sparse: SparseCache,
    /// 已提交段上每个 HNSW 向量字段的图（0041）。与稀疏倒排同样随块共享、随块释放，克隆块数据时不复制。
    pub(crate) graphs: GraphCache,
    /// 各列是否满足 Python JSON 解码无错充分条件的无锁原子缓存（0050）；克隆块数据时重置为未知。
    pub(crate) json_safe: JsonSafeCache,
}

impl std::ops::Deref for ChunkData {
    type Target = DecodedData;

    fn deref(&self) -> &DecodedData {
        &self.decoded
    }
}

impl ChunkData {
    /// 第 `col` 列的所有非空行是否均满足 Python JSON 解码无错充分条件（0050 §3.2）：
    /// - `Json`：全部非空行字节数 `< JSON_SAFE_MAX_BYTES`（9997）且合法 UTF-8；
    /// - `VarChar`（含 `DataType::Geometry`）：全部非空行字节数 `< JSON_SAFE_MAX_BYTES`（9997）；
    /// - 其他类型保守返回 `false`。
    ///
    /// 首次访问扫描并原子缓存，后续 O(1) 无锁读（`Relaxed`）；槽位缺失时退回无缓存扫描避免越界。
    pub(crate) fn json_decode_safe(&self, col: usize) -> bool {
        use std::sync::atomic::Ordering;
        let slot = self.json_safe.0.get(col);
        if let Some(slot) = slot {
            match slot.load(Ordering::Relaxed) {
                1 => return true,
                2 => return false,
                _ => {}
            }
        }
        let safe = match self.columns.get(col) {
            Some(column) => {
                let validity = column.validity();
                match column.values() {
                    ColumnData::Json(rows) => rows.iter().enumerate().all(|(row, bytes)| {
                        validity.is_some_and(|v| !v.get(row))
                            || (bytes.len() < crate::filter::JSON_SAFE_MAX_BYTES
                                && std::str::from_utf8(bytes).is_ok())
                    }),
                    ColumnData::VarChar(rows) => rows.iter().enumerate().all(|(row, text)| {
                        validity.is_some_and(|v| !v.get(row))
                            || text.len() < crate::filter::JSON_SAFE_MAX_BYTES
                    }),
                    _ => false,
                }
            }
            None => false,
        };
        if let Some(slot) = slot {
            slot.store(if safe { 1 } else { 2 }, Ordering::Relaxed);
        }
        safe
    }
}

/// 块上各列的无锁 JSON 解码安全缓存（0050）：`0 = 未知`，`1 = 安全`，`2 = 不安全`。
/// 克隆块数据时重置为全 `0`，防止 `merge_tail` 合并新行后沿用旧块的缓存结论。
pub(crate) struct JsonSafeCache(Vec<std::sync::atomic::AtomicU8>);

impl JsonSafeCache {
    pub(crate) fn new(columns: usize) -> Self {
        Self(
            (0..columns)
                .map(|_| std::sync::atomic::AtomicU8::new(0))
                .collect(),
        )
    }
}

impl Clone for JsonSafeCache {
    fn clone(&self) -> Self {
        Self::new(self.0.len())
    }
}

impl std::fmt::Debug for JsonSafeCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JsonSafeCache")
    }
}

/// 一个已提交块的解码数据与范数，发布时成为一块（0047）。
#[derive(Debug)]
pub(crate) struct Piece {
    pub(crate) data: DecodedData,
    pub(crate) norms: FloatBuf,
}

impl Piece {
    pub(crate) fn rows(&self) -> usize {
        self.data.seqs.len()
    }

    /// 每个向量列恰有 `行数 × 维度` 个值、范数恰有 `行数 × 向量列数` 个。解码时向量列先是长度为 0 的占位，
    /// 漏掉冻结的路径会在这里报错，而不是发布出空的向量列。
    fn check_vectors(&self) -> Result<()> {
        let n = self.rows();
        let mut vectors = 0;
        for column in &self.data.columns {
            if let ColumnData::FloatVector { dim, values } = column.values() {
                vectors += 1;
                if Some(values.len()) != n.checked_mul(*dim) {
                    return Err(EngineError::Storage(
                        "published vector values are incomplete".into(),
                    ));
                }
            }
        }
        if Some(self.norms.len()) != n.checked_mul(vectors) {
            return Err(EngineError::Storage(
                "published vector norms are incomplete".into(),
            ));
        }
        Ok(())
    }
}

/// 对批按 [`CHUNK_ROWS`] 取零复制切片，逐片解码；解码本来就复制一次，峰值与整批解码相同。
/// 各片的向量写进同一个源缓冲区，范数在整源上一次算出（0047「同源向量连续存放」）。
/// 空批也产生一片，交给发布校验拒绝，而不是静默当作没有数据。
#[cfg(test)]
pub(crate) fn decode_pieces(
    schema: &CollectionSchema,
    batch: &arrow_array::RecordBatch,
) -> std::result::Result<Vec<Piece>, crate::storage::arrow_data::ArrowDataError> {
    decode_slices(schema, batch, CHUNK_ROWS)
}

#[cfg(test)]
fn decode_slices(
    schema: &CollectionSchema,
    batch: &arrow_array::RecordBatch,
    rows: usize,
) -> std::result::Result<Vec<Piece>, crate::storage::arrow_data::ArrowDataError> {
    use crate::storage::arrow_data::{SourceVectors, decode_data_batch_into};
    let total = batch.num_rows();
    let mut sink = SourceVectors::reserve(schema, total)?;
    let mut parts = Vec::with_capacity(total.div_ceil(rows).max(1));
    let mut offset = 0;
    loop {
        let len = rows.min(total - offset);
        let slice = batch.slice(offset, len);
        parts.push(decode_data_batch_into(schema, &slice, &mut sink)?);
        offset += len;
        if offset == total {
            break;
        }
    }
    let norms = sink.freeze(None, parts.iter_mut())?;
    Ok(parts
        .into_iter()
        .zip(norms)
        .map(|(data, norms)| Piece { data, norms })
        .collect())
}

/// 发布前核对一个源的块片满足 0047 的不变量 1、2，返回总行数：除最后一片外都恰为 [`CHUNK_ROWS`] 行，
/// 每片非空，向量与范数同行数相符。源内行号由此按 [`piece_of`] 换算成块片与片内行号。
fn piece_rows(pieces: &[Piece]) -> Result<usize> {
    let mut rows = 0_usize;
    for (index, piece) in pieces.iter().enumerate() {
        let n = piece.rows();
        if n == 0 || n > CHUNK_ROWS || (index + 1 < pieces.len() && n != CHUNK_ROWS) {
            return Err(EngineError::Storage(
                "published blocks do not follow the block size".into(),
            ));
        }
        piece.check_vectors()?;
        rows += n;
    }
    Ok(rows)
}

/// 源内行号所在的块片与片内行号；块片须已经 [`piece_rows`] 核对。
fn piece_of(row: usize) -> (usize, usize) {
    (row / CHUNK_ROWS, row % CHUNK_ROWS)
}

/// 回收输出的各块：位次即输出内的行号；存活位与来源号依赖最新状态，由发布填入。
pub(crate) fn reclaim_pieces(
    prepared: &mut crate::storage::compaction::Prepared,
    placeholder: SourceId,
) -> Vec<Chunk> {
    let mut start = 0;
    prepared
        .outputs
        .iter_mut()
        .flat_map(|output| std::mem::take(&mut output.pieces))
        .map(|piece| {
            let end = start + piece.rows();
            let orders = (start as u64..end as u64).collect();
            let live = SourceBits::new(piece.rows());
            let chunk = committed_chunk(piece, orders, live, placeholder, start);
            start = end;
            chunk
        })
        .collect()
}

/// 由块片建一个已提交块；`orders` 与 `live` 为片内各行的。
pub(crate) fn committed_chunk(
    piece: Piece,
    orders: Vec<u64>,
    live: SourceBits,
    source: SourceId,
    row_start: usize,
) -> Chunk {
    let ncols = piece.data.columns.len();
    Chunk {
        data: Arc::new(ChunkData {
            decoded: Arc::new(piece.data),
            norms: piece.norms,
            orders,
            sparse: SparseCache::default(),
            graphs: GraphCache::default(),
            json_safe: JsonSafeCache::new(ncols),
        }),
        live,
        global_live: None,
        generation: 0,
        source,
        row_start,
        source_rank: 0,
    }
}

/// 块上每个稀疏字段的倒排（0030、0048）。随块共享、随块释放；
/// 克隆块数据时不复制。只在计算池之外读写，计算任务只构建、不碰槽位（0005）。
struct SparseCache(crate::lock_order::Mutex<Vec<(usize, Arc<crate::sparse_index::Postings>)>, 6>);

impl Default for SparseCache {
    fn default() -> Self {
        Self(crate::lock_order::Mutex::new(Vec::new()))
    }
}

impl Clone for SparseCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl std::fmt::Debug for SparseCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SparseCache")
    }
}

impl SparseCache {
    fn get(&self, field: usize) -> Option<Arc<crate::sparse_index::Postings>> {
        self.0
            .lock()
            .iter()
            .find(|(f, _)| *f == field)
            .map(|(_, postings)| Arc::clone(postings))
    }

    /// 只在代号仍是取快照时的值时写入：release / 索引变更先递增代号再清空槽位，
    /// 在槽位锁内比对代号就不会把作废的结果写回。并发的首次检索各自构建，先写入者为准。
    fn publish(
        &self,
        field: usize,
        postings: &Arc<crate::sparse_index::Postings>,
        epoch: &std::sync::atomic::AtomicU64,
        seen: u64,
    ) {
        let mut slots = self.0.lock();
        if epoch.load(std::sync::atomic::Ordering::SeqCst) == seen
            && !slots.iter().any(|(f, _)| *f == field)
        {
            slots.push((field, Arc::clone(postings)));
        }
    }

    fn clear(&self) {
        self.0.lock().clear();
    }
}

/// 已提交块上的 HNSW 图槽位（0041 第 3 步）。叶子锁；检索与构建线程只在锁外使用取出的 `Arc`。
pub(crate) struct GraphCache(crate::lock_order::Mutex<Vec<(usize, Arc<crate::hnsw::Graph>)>, 6>);

impl Default for GraphCache {
    fn default() -> Self {
        Self(crate::lock_order::Mutex::new(Vec::new()))
    }
}

impl Clone for GraphCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl std::fmt::Debug for GraphCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GraphCache")
    }
}

impl GraphCache {
    pub(crate) fn get(&self, field: usize) -> Option<Arc<crate::hnsw::Graph>> {
        self.0
            .lock()
            .iter()
            .find(|(f, _)| *f == field)
            .map(|(_, graph)| Arc::clone(graph))
    }

    /// 与 [`SparseCache::publish`] 同理：只在图代号仍是任务取得时的值时写入，作废的图不会写回。
    pub(crate) fn publish(
        &self,
        field: usize,
        graph: Arc<crate::hnsw::Graph>,
        epoch: &std::sync::atomic::AtomicU64,
        seen: u64,
    ) -> bool {
        let mut slots = self.0.lock();
        if epoch.load(std::sync::atomic::Ordering::SeqCst) != seen
            || slots.iter().any(|(f, _)| *f == field)
        {
            return false;
        }
        slots.push((field, graph));
        true
    }

    fn clear(&self) {
        self.0.lock().clear();
    }
}

/// 3.x `_resolve_anns_field`：默认取第一个 FLOAT_VECTOR；只有稀疏字段时必须显式指定。
fn resolve_anns_field(
    schema: &CollectionSchema,
    vector_pos: Option<usize>,
    anns_field: Option<&str>,
) -> Result<usize> {
    let Some(name) = anns_field else {
        return vector_pos.ok_or_else(|| {
            EngineError::schema(
                "collection has no FLOAT_VECTOR field; specify anns_field explicitly for sparse search",
            )
        });
    };
    let pos = schema
        .fields
        .iter()
        .position(|f| f.name == name)
        .ok_or_else(|| {
            EngineError::schema(format!("anns_field {} not found in schema", py_repr(name)))
        })?;
    let field = &schema.fields[pos];
    if !field.data_type.is_any_vector() {
        return Err(EngineError::schema(format!(
            "anns_field {} is not a vector field (dtype={})",
            py_repr(name),
            field.data_type.name()
        )));
    }
    Ok(pos)
}

/// 3.x `Collection.resolve_search_metric` 的稠密字段分支：请求的度量先转大写，空串与缺失相同；
/// 没有请求时用该字段索引的度量，再没有时用 COSINE。索引度量为 BM25 / NONE 时同样报错。
fn resolve_field_metric(
    indexes: &[IndexSpec],
    field: &FieldSchema,
    requested: Option<&str>,
) -> Result<Metric> {
    // 3.x：稀疏字段先校验已有的定义，请求的度量只能是期望的度量（BM25 输出字段为 BM25，其余为 IP）。
    if field.data_type.is_sparse_vector() {
        let expected = crate::index::sparse_metric(field);
        if let Some(spec) = indexes.iter().find(|spec| spec.field_name == field.name) {
            crate::index::check_sparse_config(
                field,
                &spec.index_type,
                &spec.metric_type,
                &spec.params,
                &spec.search_params,
            )?;
        }
        // 与稠密分支不同，3.x 这里只放行 None：空串照样不是期望的度量。
        if let Some(metric) = requested.map(str::to_uppercase)
            && metric != expected
        {
            return Err(EngineError::schema(format!(
                "sparse field {} requires metric {expected}, got {}",
                py_repr(&field.name),
                py_repr(&metric)
            )));
        }
        return Ok(if field.is_function_output {
            Metric::Bm25
        } else {
            Metric::Ip
        });
    }
    let metric = requested
        .map(str::to_uppercase)
        .filter(|m| !m.is_empty())
        .or_else(|| {
            indexes
                .iter()
                .find(|spec| spec.field_name == field.name)
                .map(|spec| spec.metric_type.clone())
        })
        .unwrap_or_else(|| "COSINE".to_owned());
    Metric::parse(&metric).ok_or_else(|| {
        EngineError::schema(format!(
            "field {}: unsupported dense metric {}",
            py_repr(&field.name),
            py_repr(&metric)
        ))
    })
}

/// 3.x `empty_results` 对负 top_k 的 `ValueError`（code 1）。
fn negative_top_k() -> EngineError {
    EngineError::invalid("top_k must be a non-negative integer")
}

/// 快照中按数据源连续排列的块的下标范围，按源序。
fn source_ranges(chunks: &[Chunk]) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let mut start = 0;
    while start < chunks.len() {
        let source = chunks[start].source;
        let end = start
            + chunks[start..]
                .iter()
                .take_while(|c| c.source == source)
                .count();
        out.push(start..end);
        start = end;
    }
    out
}

/// 在快照块表的副本上求值过滤，返回清掉不匹配行有效位的块表。
fn filter_chunks(
    snapshot: &[Chunk],
    predicate: &crate::filter::Predicate,
    filtering: Filtering<'_>,
) -> Result<Vec<Chunk>> {
    let mut chunks = snapshot.to_vec();
    let mut _serial = None;
    if let Filtering::Parallel(compute, grain) = filtering {
        match filter_parallel(&mut chunks, predicate, compute, grain) {
            Batch::Adopted => return Ok(chunks),
            Batch::NotTried => {}
            // 并行时可能已改动部分块的有效位，串行路径从快照重新开始。
            Batch::Failed => chunks = snapshot.to_vec(),
        }
        // 串行求值期间计入，按节奏提交的其他请求相应少占处理器（`Compute::serial_filter`）。
        _serial = Some(compute.serial_filter());
    }
    for range in source_ranges(&chunks) {
        #[cfg(test)]
        if let Filtering::Parallel(compute, _) = filtering {
            SERIAL_COUNTED.with(|n| n.set(Some(compute.serial_filter_count())));
        }
        filter_source(&mut chunks[range], predicate)?;
    }
    Ok(chunks)
}

/// 过滤求值的执行方式（0045）。
#[derive(Clone, Copy)]
enum Filtering<'a> {
    /// 逐源 [`filter_source`]：串行入口，也是并行出错时的重跑路径与对拍基准。
    Serial,
    Parallel(&'a Compute, FilterGrain),
}

impl<'a> Filtering<'a> {
    fn service(compute: &'a Compute) -> Self {
        Self::Parallel(compute, FilterGrain::SERVICE)
    }
}

/// 并行过滤的粒度。叶子任务的行数取 `max(min_leaf_rows, ⌈可并行行数 / (线程数 × leaves_per_thread)⌉)`，
/// 叶子数随线程数封顶、不随数据量增长，各叶子的缓冲因此与行数无关（标定见 0045）。整源路线判回退 Python
/// 的源另按 `max(min_python_rows, ⌈存活行数 / (线程数 × python_segments_per_thread)⌉)` 切段：Python 求值
/// 每行慢一两个数量级，叶子大小的一段要几十 ms，切短后并发时检索的 p99 低约一成（0046「按节奏提交」）。
/// 过滤的任务都按节奏提交（[`Compute::for_each_paced`]）。按块路线与整源路线各自计算：可并行的行数低于 `min_rows` 或叶子
/// 少于 `min_leaves` 的那一部分在调用线程上串行，两部分都如此时不走批量入口。整源路线按源分批，每批的
/// 存活行不超过 `batch_rows`（单个源超过时自成一批），限制跨相保留的定位与取值的峰值。同一计算池上
/// 至多 `max_requests` 个请求同时并行，其余请求不走批量入口（[`Compute::admit_filter`]）。
#[derive(Debug, Clone, Copy)]
struct FilterGrain {
    leaves_per_thread: usize,
    min_leaf_rows: usize,
    min_rows: usize,
    min_leaves: usize,
    batch_rows: usize,
    max_requests: usize,
    python_segments_per_thread: usize,
    min_python_rows: usize,
}

impl FilterGrain {
    #[cfg(not(feature = "filter-parallel-test"))]
    const SERVICE: Self = Self {
        leaves_per_thread: 2,
        min_leaf_rows: 2048,
        min_rows: 16384,
        min_leaves: 2,
        batch_rows: 1 << 22,
        max_requests: 1,
        python_segments_per_thread: 16,
        min_python_rows: 2048,
    };
    /// 端到端与差分用例的数据量都低于生产门槛；测试构建取最小粒度（按块路线每块一个叶子、整源路线每行
    /// 一个叶子、Python 求值每行一段、每个源一批、不限并发请求数），单个叶子也走批量入口（在调用线程上
    /// 执行），使打包、分段推断、写回与出错重跑都被走到。
    #[cfg(feature = "filter-parallel-test")]
    const SERVICE: Self = Self {
        leaves_per_thread: usize::MAX,
        min_leaf_rows: 1,
        min_rows: 0,
        min_leaves: 1,
        batch_rows: 1,
        max_requests: usize::MAX,
        python_segments_per_thread: usize::MAX,
        min_python_rows: 1,
    };

    fn leaf_rows(&self, total: usize, threads: usize) -> usize {
        split_rows(total, threads, self.leaves_per_thread, self.min_leaf_rows)
    }

    fn python_rows(&self, total: usize, threads: usize) -> usize {
        split_rows(
            total,
            threads,
            self.python_segments_per_thread,
            self.min_python_rows,
        )
    }
}

fn split_rows(total: usize, threads: usize, per_thread: usize, min_rows: usize) -> usize {
    let parts = threads.saturating_mul(per_thread).max(1);
    total.div_ceil(parts).max(min_rows)
}

enum Batch {
    /// 结果已写入块表。
    Adopted,
    /// 未改动块表，由串行路径求值。
    NotTried,
    /// 有失败，块表可能已部分改动，须从快照重新串行求值。
    Failed,
}

/// 叶子任务：按块序相邻的若干块（`tasks` 的一段），各自的按块结果。
struct FilterLeaf {
    tasks: std::ops::Range<usize>,
    masks: Option<Vec<SourceBits>>,
}

/// 批量入口的分工：可逐块求值的源中有存活行的块（`tasks`，按块序）、走整源路线的源（`whole`，按源序）、
/// 把 `tasks` 切成相邻区间的叶子，以及叶子覆盖的总行数。
#[derive(Debug)]
struct FilterPlan {
    tasks: Vec<usize>,
    whole: Vec<std::ops::Range<usize>>,
    leaves: Vec<std::ops::Range<usize>>,
    total: usize,
}

fn plan_leaves(
    chunks: &[Chunk],
    chunk_local: bool,
    grain: FilterGrain,
    threads: usize,
) -> FilterPlan {
    let mut tasks = Vec::new();
    let mut whole = Vec::new();
    for range in source_ranges(chunks) {
        let (live, rows) = chunks[range.clone()]
            .iter()
            .fold((0, 0), |(live, rows), chunk| {
                (live + chunk.live.count_live(), rows + chunk.live.len)
            });
        if chunk_local && live * 2 >= rows {
            tasks.extend(range.filter(|&i| chunks[i].live.any_live()));
        } else {
            whole.push(range);
        }
    }
    let total: usize = tasks.iter().map(|&i| chunks[i].live.len).sum();
    let leaf_rows = grain.leaf_rows(total, threads);
    let mut leaves = Vec::new();
    let (mut start, mut rows) = (0, 0);
    for (end, &i) in tasks.iter().enumerate() {
        rows += chunks[i].live.len;
        if rows >= leaf_rows {
            leaves.push(start..end + 1);
            (start, rows) = (end + 1, 0);
        }
    }
    if start < tasks.len() {
        leaves.push(start..tasks.len());
    }
    FilterPlan {
        tasks,
        whole,
        leaves,
        total,
    }
}

/// S1（`!requires_source_rows()`）按块分工：每块只访问存活行且无整源回落，不受 `live * 2 >= rows`
/// 限制；总行数与叶子打包按 `live.count_live()` 统计，避免极稀疏表误触发并行调度（0050）。
fn plan_s1_leaves(chunks: &[Chunk], grain: FilterGrain, threads: usize) -> FilterPlan {
    let tasks: Vec<usize> = chunks
        .iter()
        .enumerate()
        .filter_map(|(i, c)| c.live.any_live().then_some(i))
        .collect();
    let total: usize = tasks.iter().map(|&i| chunks[i].live.count_live()).sum();
    let leaf_rows = grain.leaf_rows(total, threads);
    let mut leaves = Vec::new();
    let (mut start, mut rows) = (0, 0);
    for (end, &i) in tasks.iter().enumerate() {
        rows += chunks[i].live.count_live();
        if rows >= leaf_rows {
            leaves.push(start..end + 1);
            (start, rows) = (end + 1, 0);
        }
    }
    if start < tasks.len() {
        leaves.push(start..tasks.len());
    }
    FilterPlan {
        tasks,
        whole: Vec::new(),
        leaves,
        total,
    }
}

/// 并行过滤（0045、0050）。S1 非空简单谓词（`!requires_source_rows()`）所有有活行的块均按块并行；
/// 可逐块求值的布尔树（`chunk_local`、存活行不少于一半）中有存活行的块跨源平铺、打包成叶子，一次
/// `for_each_paced`（第 1 步）；其余源走整源路线，能分相时跨源分相并行（第 2 步，见 [`filter_staged`]），
/// 否则在调用线程上按源序串行。成功时结果与串行逐位相同，但报错的文案与先后取决于串行的遍历顺序、按块
/// 失败后的整源回落与整源的类型推断，因此任何失败（含整源路线的源出错）都不返回错误，由调用方整体回到
/// 串行路径重跑；整源判回退 Python 不是失败，分相时同样并行求值。并行前先取并发准入的名额，取不到时
/// 不走批量入口。
fn filter_parallel(
    chunks: &mut [Chunk],
    predicate: &crate::filter::Predicate,
    compute: &Compute,
    grain: FilterGrain,
) -> Batch {
    if predicate.is_empty() {
        return Batch::NotTried;
    }
    let s1 = !predicate.requires_source_rows();
    let threads = compute.threads();
    let plan = if s1 {
        plan_s1_leaves(chunks, grain, threads)
    } else {
        plan_leaves(chunks, predicate.chunk_local(), grain, threads)
    };
    let chunked = plan.total >= grain.min_rows && plan.leaves.len() >= grain.min_leaves.max(1);
    let staged = if s1 {
        None
    } else {
        predicate
            .staged_keys()
            .and_then(|keys| Some((keys, plan_staged(chunks, &plan.whole, grain, threads)?)))
    };
    if !chunked && staged.is_none() {
        return Batch::NotTried;
    }
    // 名额绑定到具名变量、持有到返回；写成 `_` 会立即归还。
    let Some(_admission) = compute.admit_filter(grain.max_requests) else {
        return Batch::NotTried;
    };
    let FilterPlan {
        tasks,
        whole,
        leaves,
        ..
    } = plan;
    if chunked {
        let mut leaves: Vec<FilterLeaf> = leaves
            .into_iter()
            .map(|tasks| FilterLeaf { tasks, masks: None })
            .collect();
        {
            let chunks: &[Chunk] = chunks;
            let tasks = &tasks;
            compute.for_each_paced(&mut leaves, |leaf| {
                leaf.masks = tasks[leaf.tasks.clone()]
                    .iter()
                    .map(|&i| {
                        if s1 {
                            predicate.evaluate(&chunks[i].columns, &chunks[i].live).ok()
                        } else {
                            predicate.evaluate_chunk(&chunks[i].columns, &chunks[i].live)
                        }
                    })
                    .collect();
            });
        }
        for leaf in leaves {
            let Some(masks) = leaf.masks else {
                return Batch::Failed;
            };
            for (&i, mask) in tasks[leaf.tasks].iter().zip(masks) {
                chunks[i].live = mask;
            }
        }
    } else {
        for i in tasks {
            let mask = if s1 {
                predicate.evaluate(&chunks[i].columns, &chunks[i].live).ok()
            } else {
                predicate.evaluate_chunk(&chunks[i].columns, &chunks[i].live)
            };
            let Some(mask) = mask else {
                return Batch::Failed;
            };
            chunks[i].live = mask;
        }
    }
    match staged {
        Some((keys, plan)) => {
            let ok = if predicate.has_pre_screen() {
                filter_staged_prescreen(chunks, &plan, predicate, compute, grain)
            } else {
                filter_staged(chunks, &plan, &keys, predicate, compute)
            };
            if !ok {
                return Batch::Failed;
            }
        }
        None => {
            for range in whole {
                if filter_whole_source(&mut chunks[range], predicate).is_err() {
                    return Batch::Failed;
                }
            }
        }
    }
    #[cfg(test)]
    ADMISSION_HELD_AT_END.with(|held| held.set(compute.admit_filter(grain.max_requests).is_none()));
    Batch::Adopted
}

#[cfg(test)]
thread_local! {
    /// 批量入口采用前名额是否仍被占用：名额误绑到 `_` 时取得即归还，结果不变，只能由此观察。
    static ADMISSION_HELD_AT_END: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// 服务入口转为串行求值时计算池记下的串行过滤数；不计入时结果不变，只能由此观察。
    static SERIAL_COUNTED: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// 0050 支柱 3：组合预筛（`ModeA` / `ModeB`）在串行或并行入口实际采纳的源次数，供测试确认未退化为恒不触发。
    static PRE_SCREEN_HITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn source_json_safe(chunks: &[Chunk], col: usize) -> bool {
    chunks
        .iter()
        .all(|c| !c.live.any_live() || c.json_decode_safe(col))
}

/// 整源路线分相并行的分工：有存活行的源（块区间、存活行数），按 `batch_rows` 分成的批（`sources` 的
/// 相邻区间），每个叶子的行数，以及 Python 求值每段的行数。
#[derive(Debug)]
struct StagedPlan {
    sources: Vec<(std::ops::Range<usize>, usize)>,
    batches: Vec<std::ops::Range<usize>>,
    leaf_rows: usize,
    python_rows: usize,
}

/// 存活行为 0 的源不进计划，与串行一样不推断、不校验字面量、不求值。存活行总数低于 `min_rows` 或叶子
/// 少于 `min_leaves` 时返回 `None`，由调用方串行走整源路线。
fn plan_staged(
    chunks: &[Chunk],
    whole: &[std::ops::Range<usize>],
    grain: FilterGrain,
    threads: usize,
) -> Option<StagedPlan> {
    let sources: Vec<_> = whole
        .iter()
        .map(|range| {
            let live: usize = chunks[range.clone()]
                .iter()
                .map(|c| c.live.count_live())
                .sum();
            (range.clone(), live)
        })
        .filter(|&(_, live)| live > 0)
        .collect();
    let total: usize = sources.iter().map(|&(_, live)| live).sum();
    let leaf_rows = grain.leaf_rows(total, threads);
    let leaves: usize = sources
        .iter()
        .map(|&(_, live)| live.div_ceil(leaf_rows))
        .sum();
    if total < grain.min_rows || leaves < grain.min_leaves.max(1) {
        return None;
    }
    let mut batches = Vec::new();
    let (mut start, mut rows) = (0, 0);
    for (i, &(_, live)) in sources.iter().enumerate() {
        if i > start && rows + live > grain.batch_rows {
            batches.push(start..i);
            (start, rows) = (i, 0);
        }
        rows += live;
    }
    if start < sources.len() {
        batches.push(start..sources.len());
    }
    Some(StagedPlan {
        sources,
        batches,
        leaf_rows,
        python_rows: grain.python_rows(total, threads),
    })
}

/// 分相的叶子：一个源（批内下标 `source`）存活行序列的一段 `rows`，及这一段上各键的取值与推断统计、
/// 列式求值的结论。
struct StagedLeaf<'a> {
    source: usize,
    rows: std::ops::Range<usize>,
    values: Vec<Vec<Option<&'a serde_json::Value>>>,
    scans: Vec<crate::filter::KeyScan<'a>>,
    staged: crate::filter::Staged,
}

/// 裁决为回退 Python 的源按 `python_rows` 重新切出的一段及其 Python 求值的掩码。
struct PythonSegment {
    source: usize,
    rows: std::ops::Range<usize>,
    mask: Option<SourceBits>,
}

/// 一个源的裁决（0045 第 2 步补充）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Columnar,
    Python,
    Failed,
}

/// 由一个源各段（按段序）的结论裁决，按串行的先后：
/// 1. 任何一段取列出错：串行在推断之前报错。
/// 2. 第一个有段未通过转换的键，按段序第一个未通过的段决定：溢出即出错、回退即 Python。这正是串行按
///    键序推断、键内按行序转换遇到的第一个失败；串行在这里定论，不会走到求值，其余段的求值结论无关。
/// 3. 各段都通过转换（或只差推断回退的键）时：任何一段求值出错即出错。这一条是保守的：一段在前一项
///    回退、另一段在后一项出错时串行判回退，这里交给串行，结果仍由串行给出。
/// 4. 否则任何一段判回退（推断回退或列式求值回退）整源走 Python，全部列式成功则拼回掩码。
fn verdict<'a>(segments: impl Iterator<Item = &'a crate::filter::Staged>) -> Verdict {
    use crate::filter::Staged;
    let mut first: Option<(usize, bool)> = None;
    let (mut unread, mut failed, mut python) = (false, false, false);
    for staged in segments {
        match *staged {
            Staged::Unread => unread = true,
            Staged::Unconverted { key, overflow } => {
                if first.is_none_or(|(k, _)| key < k) {
                    first = Some((key, overflow));
                }
            }
            Staged::Matched(_) => {}
            Staged::Python => python = true,
            Staged::Failed => failed = true,
        }
    }
    match first {
        _ if unread => Verdict::Failed,
        Some((_, true)) => Verdict::Failed,
        Some((_, false)) => Verdict::Python,
        None if failed => Verdict::Failed,
        None if python => Verdict::Python,
        None => Verdict::Columnar,
    }
}

/// 整源路线的分相并行（0045 第 2 步），逐批执行：列出各源的存活行（按 3.x 的遍历先后）→ 并行收集各段
/// 引用的动态键取值并各自统计推断 → 逐源按段序合并推断、定类型 → 并行做转换检查、物化与求值 → 逐源
/// 裁决 → 判回退 Python 的源按更短的段并行做 Python 求值 → 写回。各相对一批中的全部源按节奏提交一次。任何源裁决
/// 为出错、或 Python 求值出错都返回 false，块表可能已部分改动。
fn filter_staged(
    chunks: &mut [Chunk],
    plan: &StagedPlan,
    keys: &[&str],
    predicate: &crate::filter::Predicate,
    compute: &Compute,
) -> bool {
    for batch in plan.batches.iter().cloned() {
        let sources = &plan.sources[batch];
        let Some((locations, leaves)) =
            staged_masks(chunks, sources, keys, predicate, compute, plan)
        else {
            return false;
        };
        for (source, rows, mask) in leaves {
            let base = sources[source].0.start;
            clear_rows(
                &mut chunks[base..],
                locations[source][rows]
                    .iter()
                    .enumerate()
                    .filter(|&(j, _)| !mask.get(j))
                    .map(|(_, &location)| location),
            );
        }
    }
    true
}

/// 一个源按行序排列的存活行定位（源内块下标、块内行号）。
type LiveRows = Vec<(usize, usize)>;

/// 一段的求值结果：所属源、在该源定位中的区间、该段各行是否命中。
type SegmentMask = (usize, std::ops::Range<usize>, SourceBits);

/// 一批源的分相求值，返回各源的存活行定位与各段结果。
fn staged_masks(
    chunks: &[Chunk],
    sources: &[(std::ops::Range<usize>, usize)],
    keys: &[&str],
    predicate: &crate::filter::Predicate,
    compute: &Compute,
    plan: &StagedPlan,
) -> Option<(Vec<LiveRows>, Vec<SegmentMask>)> {
    let leaf_rows = plan.leaf_rows.max(1);
    let locations: Vec<LiveRows> = sources
        .iter()
        .map(|(range, _)| ordered_live_rows(&chunks[range.clone()]))
        .collect();
    let mut leaves: Vec<StagedLeaf> = Vec::new();
    for (source, rows) in locations.iter().enumerate() {
        for start in (0..rows.len()).step_by(leaf_rows) {
            leaves.push(StagedLeaf {
                source,
                rows: start..rows.len().min(start + leaf_rows),
                values: Vec::new(),
                scans: Vec::new(),
                staged: crate::filter::Staged::Failed,
            });
        }
    }
    let segment = |source: usize, rows: &std::ops::Range<usize>| -> (&[Chunk], &[(usize, usize)]) {
        (
            &chunks[sources[source].0.clone()],
            &locations[source][rows.clone()],
        )
    };
    // 键集为空（Python 路线的树）时没有要收集与推断的取值，各叶子的 `values` 与 `scans` 保持为空。
    if !keys.is_empty() {
        compute.for_each_paced(&mut leaves, |leaf| {
            let (chunks, locations) = segment(leaf.source, &leaf.rows);
            let meta: Vec<_> = locations
                .iter()
                .map(|&(i, row)| chunks[i].meta.as_ref().map(|m| &m[row]))
                .collect();
            leaf.values = keys
                .iter()
                .map(|key| crate::filter::key_values(&meta, key))
                .collect();
            leaf.scans = leaf
                .values
                .iter()
                .map(|values| crate::filter::KeyScan::scan(values))
                .collect();
        });
    }
    // 推断依赖整个源的行序（顶层停止、对象字段的首次出现顺序），逐源按段序合并。
    let mut types: Vec<Vec<crate::filter::KeyType>> = Vec::with_capacity(sources.len());
    let mut merged: Vec<Option<crate::filter::KeyScan>> = Vec::new();
    let mut current = None;
    for leaf in &mut leaves {
        if current != Some(leaf.source) {
            if current.is_some() {
                types.push(resolve_scans(&mut merged));
            }
            current = Some(leaf.source);
            merged = keys.iter().map(|_| None).collect();
        }
        for (slot, scan) in merged.iter_mut().zip(std::mem::take(&mut leaf.scans)) {
            *slot = Some(match slot.take() {
                Some(done) => done.then(scan),
                None => scan,
            });
        }
    }
    if current.is_some() {
        types.push(resolve_scans(&mut merged));
    }
    if predicate.python_backend() {
        // 见 `python_backend`：各段直接判回退 Python，不取列、不求值。
        for leaf in &mut leaves {
            leaf.staged = crate::filter::Staged::Python;
        }
    } else {
        compute.for_each_paced(&mut leaves, |leaf| {
            let (chunks, locations) = segment(leaf.source, &leaf.rows);
            let rows = dynamic_rows(chunks, locations);
            leaf.staged = predicate.evaluate_segment(&rows, &types[leaf.source], &leaf.values);
            leaf.values = Vec::new();
        });
    }
    // 叶子按源连续排列，每个源至少一个叶子（零存活源不进计划）。
    let verdicts: Vec<Verdict> = leaves
        .chunk_by(|a, b| a.source == b.source)
        .map(|segments| verdict(segments.iter().map(|leaf| &leaf.staged)))
        .collect();
    if verdicts.len() != sources.len() || verdicts.contains(&Verdict::Failed) {
        return None;
    }
    // Python 求值没有跨行状态（见 `evaluate_python_segment`），段的切法不影响结果。
    let python_rows = plan.python_rows.max(1);
    let mut python: Vec<PythonSegment> = Vec::new();
    for (source, rows) in locations.iter().enumerate() {
        if verdicts[source] == Verdict::Python {
            for start in (0..rows.len()).step_by(python_rows) {
                python.push(PythonSegment {
                    source,
                    rows: start..rows.len().min(start + python_rows),
                    mask: None,
                });
            }
        }
    }
    compute.for_each_paced(&mut python, |part| {
        let (chunks, locations) = segment(part.source, &part.rows);
        part.mask = predicate.evaluate_python_segment(&dynamic_rows(chunks, locations));
    });
    let mut masks = Vec::with_capacity(leaves.len() + python.len());
    for leaf in leaves {
        match (verdicts[leaf.source], leaf.staged) {
            (Verdict::Columnar, crate::filter::Staged::Matched(mask)) => {
                masks.push((leaf.source, leaf.rows, mask));
            }
            (Verdict::Python, _) => {}
            _ => return None,
        }
    }
    for part in python {
        masks.push((part.source, part.rows, part.mask?));
    }
    Some((locations, masks))
}

/// 按键序取推断成功的前缀：串行在第一个推断回退的键处判定回退，之后的键不再推断。
fn resolve_scans<'a>(
    merged: &mut [Option<crate::filter::KeyScan<'a>>],
) -> Vec<crate::filter::KeyType<'a>> {
    merged
        .iter_mut()
        .map_while(|scan| scan.take().and_then(crate::filter::KeyScan::resolve))
        .collect()
}

/// 0050 支柱 3：含组合预筛或无动态键 `Hybrid` 跳相计划的并行分相求值。
/// 对每个源独立判定 `ModeA`/`ModeB`/`SkipColumnarFull`；第 1 相在无修改的前提下并行算完预筛掩码，
/// 整源全为 `Some` 才写回并按残余合取项求值，任一块返回 `None` 则保留原块不改动、该源降级为完整 Python 表达式
/// （不返回 `false`，严守 0046 既有不变量）。仅残余/完整 Python 求值本身报错时才返回 `false`。
fn filter_staged_prescreen(
    chunks: &mut [Chunk],
    plan: &StagedPlan,
    predicate: &crate::filter::Predicate,
    compute: &Compute,
    grain: FilterGrain,
) -> bool {
    use crate::filter::PreScreenMode;
    let threads = compute.threads();
    for batch in plan.batches.iter().cloned() {
        let sources = &plan.sources[batch];
        let modes: Vec<Option<PreScreenMode>> = sources
            .iter()
            .map(|(range, _)| {
                predicate.choose_pre_screen(|col| source_json_safe(&chunks[range.clone()], col))
            })
            .collect();
        // 无动态键 Hybrid 的某源未通过 `hybrid_skip_json_cols` 判定时，按常规分相走列式以保持报错先后。
        if !predicate.python_backend() && modes.iter().any(Option::is_none) {
            let Some((locations, leaves)) =
                staged_masks(chunks, sources, &[], predicate, compute, plan)
            else {
                return false;
            };
            for (source, rows, mask) in leaves {
                let base = sources[source].0.start;
                clear_rows(
                    &mut chunks[base..],
                    locations[source][rows]
                        .iter()
                        .enumerate()
                        .filter(|&(j, _)| !mask.get(j))
                        .map(|(_, &location)| location),
                );
            }
            continue;
        }
        let mut effective: Vec<PreScreenMode> = modes
            .into_iter()
            .map(|m| m.unwrap_or(PreScreenMode::SkipColumnarFull))
            .collect();

        // 第 1 相：列式预筛（不原地改动 `chunks`）。
        let mut pre_tasks: Vec<(usize, PreScreenMode)> = Vec::new();
        let mut source_task_ranges: Vec<std::ops::Range<usize>> = Vec::with_capacity(sources.len());
        let mut pre_total = 0_usize;
        for (s, (range, _)) in sources.iter().enumerate() {
            let start = pre_tasks.len();
            if matches!(effective[s], PreScreenMode::ModeA | PreScreenMode::ModeB) {
                for i in range.clone() {
                    if chunks[i].live.any_live() {
                        pre_tasks.push((i, effective[s]));
                        pre_total += chunks[i].live.len;
                    }
                }
            }
            source_task_ranges.push(start..pre_tasks.len());
        }
        if !pre_tasks.is_empty() {
            struct PreLeaf {
                range: std::ops::Range<usize>,
                masks: Vec<Option<SourceBits>>,
            }
            let pre_leaf_rows = grain.leaf_rows(pre_total, threads);
            let mut leaves: Vec<PreLeaf> = Vec::new();
            let (mut start, mut rows) = (0, 0);
            for (end, &(i, _)) in pre_tasks.iter().enumerate() {
                rows += chunks[i].live.len;
                if rows >= pre_leaf_rows {
                    leaves.push(PreLeaf {
                        range: start..end + 1,
                        masks: Vec::new(),
                    });
                    (start, rows) = (end + 1, 0);
                }
            }
            if start < pre_tasks.len() {
                leaves.push(PreLeaf {
                    range: start..pre_tasks.len(),
                    masks: Vec::new(),
                });
            }
            let mut pre_results: Vec<Option<SourceBits>> =
                if pre_total >= grain.min_rows && leaves.len() >= grain.min_leaves.max(1) {
                    {
                        let chunks_ref: &[Chunk] = chunks;
                        let tasks_ref = &pre_tasks;
                        compute.for_each_paced(&mut leaves, |leaf| {
                            leaf.masks = tasks_ref[leaf.range.clone()]
                                .iter()
                                .map(|&(i, mode)| {
                                    predicate.evaluate_pre_screen_chunk(
                                        mode,
                                        &chunks_ref[i].columns,
                                        &chunks_ref[i].live,
                                    )
                                })
                                .collect();
                        });
                    }
                    let mut flat = Vec::with_capacity(pre_tasks.len());
                    for leaf in leaves {
                        flat.extend(leaf.masks);
                    }
                    flat
                } else {
                    pre_tasks
                        .iter()
                        .map(|&(i, mode)| {
                            predicate.evaluate_pre_screen_chunk(
                                mode,
                                &chunks[i].columns,
                                &chunks[i].live,
                            )
                        })
                        .collect()
                };
            for (s, task_range) in source_task_ranges.into_iter().enumerate() {
                if task_range.is_empty() {
                    continue;
                }
                if pre_results[task_range.clone()].iter().all(Option::is_some) {
                    #[cfg(test)]
                    PRE_SCREEN_HITS.with(|n| n.set(n.get() + 1));
                    for (&(i, _), mask) in pre_tasks[task_range.clone()]
                        .iter()
                        .zip(&mut pre_results[task_range])
                    {
                        if let Some(mask) = mask.take() {
                            chunks[i].live = mask;
                        }
                    }
                } else {
                    effective[s] = PreScreenMode::SkipColumnarFull;
                }
            }
        }

        // 第 2 相：对各源残余存活行执行残余/完整 Python 求值（总存活低于门槛时在调用线程上串行）。
        let locations: Vec<LiveRows> = sources
            .iter()
            .map(|(range, _)| ordered_live_rows(&chunks[range.clone()]))
            .collect();
        let surviving_total: usize = locations.iter().map(Vec::len).sum();
        if surviving_total == 0 {
            continue;
        }
        let python_rows = grain.python_rows(surviving_total, threads).max(1);
        let n_parts: usize = locations
            .iter()
            .map(|rows| rows.len().div_ceil(python_rows))
            .sum();
        if surviving_total >= grain.min_rows && n_parts >= grain.min_leaves.max(1) {
            let mut python: Vec<PythonSegment> = Vec::with_capacity(n_parts);
            for (source, rows) in locations.iter().enumerate() {
                for start in (0..rows.len()).step_by(python_rows) {
                    python.push(PythonSegment {
                        source,
                        rows: start..rows.len().min(start + python_rows),
                        mask: None,
                    });
                }
            }
            {
                let chunks_ref: &[Chunk] = chunks;
                let locations_ref = &locations;
                let effective_ref = &effective;
                compute.for_each_paced(&mut python, |part| {
                    let range = sources[part.source].0.clone();
                    let locs = &locations_ref[part.source][part.rows.clone()];
                    part.mask = predicate.evaluate_python_conjuncts_segment(
                        effective_ref[part.source],
                        &dynamic_rows(&chunks_ref[range], locs),
                    );
                });
            }
            if python.iter().any(|part| part.mask.is_none()) {
                return false;
            }
            for part in python {
                let Some(mask) = part.mask else {
                    return false;
                };
                let base = sources[part.source].0.start;
                clear_rows(
                    &mut chunks[base..],
                    locations[part.source][part.rows]
                        .iter()
                        .enumerate()
                        .filter(|&(j, _)| !mask.get(j))
                        .map(|(_, &loc)| loc),
                );
            }
        } else {
            for (s, rows) in locations.iter().enumerate() {
                if rows.is_empty() {
                    continue;
                }
                let range = sources[s].0.clone();
                let Some(mask) = predicate.evaluate_python_conjuncts_segment(
                    effective[s],
                    &dynamic_rows(&chunks[range.clone()], rows),
                ) else {
                    return false;
                };
                clear_rows(
                    &mut chunks[range],
                    rows.iter()
                        .enumerate()
                        .filter(|&(j, _)| !mask.get(j))
                        .map(|(_, &loc)| loc),
                );
            }
        }
    }
    true
}

/// 对一个数据源的块求值过滤，清掉不匹配行的有效位。需要源内全部行的表达式按 3.x 对整个
/// segment / memtable 推断类型，其余逐块列式求值。
fn filter_source(chunks: &mut [Chunk], predicate: &crate::filter::Predicate) -> Result<()> {
    if !predicate.requires_source_rows() {
        for chunk in chunks.iter_mut() {
            chunk.live = predicate.evaluate(&chunk.columns, &chunk.live)?;
        }
        return Ok(());
    }
    // 按块结果全部成功才采用；任何一块求值失败都整体回到整源路径，报错按源的遍历顺序与 3.x 一致。
    // 没有存活行的块不求值，与整源路径在源内没有存活行时不求值相同。按块对块内全部行求值、整源只处理
    // 存活行：服务器实测每行约 51 ns 对每个存活行约 87 ns，存活不足一半时（删除多、尚未合并）走整源路径。
    let (live, rows) = chunks.iter().fold((0, 0), |(live, rows), chunk| {
        (live + chunk.live.count_live(), rows + chunk.live.len)
    });
    if live == 0 {
        return Ok(());
    }
    if predicate.chunk_local() && live * 2 >= rows {
        let chunked: Option<Vec<SourceBits>> = chunks
            .iter()
            .map(|chunk| {
                if chunk.live.any_live() {
                    predicate.evaluate_chunk(&chunk.columns, &chunk.live)
                } else {
                    Some(chunk.live.clone())
                }
            })
            .collect();
        if let Some(masks) = chunked {
            for (chunk, mask) in chunks.iter_mut().zip(masks) {
                chunk.live = mask;
            }
            return Ok(());
        }
    }
    if let Some(mode) = predicate.choose_pre_screen(|col| source_json_safe(chunks, col)) {
        match mode {
            crate::filter::PreScreenMode::ModeA | crate::filter::PreScreenMode::ModeB => {
                let pre_masks: Option<Vec<SourceBits>> = chunks
                    .iter()
                    .map(|chunk| {
                        if chunk.live.any_live() {
                            predicate.evaluate_pre_screen_chunk(mode, &chunk.columns, &chunk.live)
                        } else {
                            Some(chunk.live.clone())
                        }
                    })
                    .collect();
                if let Some(masks) = pre_masks {
                    #[cfg(test)]
                    PRE_SCREEN_HITS.with(|n| n.set(n.get() + 1));
                    for (chunk, mask) in chunks.iter_mut().zip(masks) {
                        chunk.live = mask;
                    }
                    return filter_whole_source_python(chunks, predicate, mode);
                }
                return filter_whole_source_python(
                    chunks,
                    predicate,
                    crate::filter::PreScreenMode::SkipColumnarFull,
                );
            }
            crate::filter::PreScreenMode::SkipColumnarFull => {
                return filter_whole_source_python(chunks, predicate, mode);
            }
        }
    }
    filter_whole_source(chunks, predicate)
}

fn filter_whole_source_python(
    chunks: &mut [Chunk],
    predicate: &crate::filter::Predicate,
    mode: crate::filter::PreScreenMode,
) -> Result<()> {
    let locations = ordered_live_rows(chunks);
    if locations.is_empty() {
        return Ok(());
    }
    let matching = {
        let rows = dynamic_rows(chunks, &locations);
        predicate.evaluate_python_conjuncts(mode, &rows)?
    };
    clear_rows(
        chunks,
        locations
            .into_iter()
            .enumerate()
            .filter(|&(index, _)| !matching.get(index))
            .map(|(_, location)| location),
    );
    Ok(())
}

/// 整源路线：按 3.x 的遍历先后收集源内存活行，对整个源推断与求值。
fn filter_whole_source(chunks: &mut [Chunk], predicate: &crate::filter::Predicate) -> Result<()> {
    let locations = ordered_live_rows(chunks);
    let matching = {
        let rows = dynamic_rows(chunks, &locations);
        predicate.evaluate_source_rows(&rows)?
    };
    clear_rows(
        chunks,
        locations
            .into_iter()
            .enumerate()
            .filter(|&(index, _)| !matching.get(index))
            .map(|(_, location)| location),
    );
    Ok(())
}

/// 清掉（块，块内行）各行的有效位。行按块相邻时复用同一个写视图，不逐行经 `SourceBits::set`
/// （见 [`SourceBits::clearer`]）。
fn clear_rows(chunks: &mut [Chunk], rows: impl IntoIterator<Item = (usize, usize)>) {
    let mut rows = rows.into_iter().peekable();
    while let Some((chunk, row)) = rows.next() {
        let mut clear = chunks[chunk].live.clearer();
        clear.clear(row);
        while let Some((_, row)) = rows.next_if(|&(next, _)| next == chunk) {
            clear.clear(row);
        }
    }
}

/// 源内的存活行，按 3.x 的遍历先后：segment 按物理行，活跃代按主键位次。
fn ordered_live_rows(chunks: &[Chunk]) -> Vec<(usize, usize)> {
    let mut locations = Vec::with_capacity(chunks.iter().map(|c| c.live.count_live()).sum());
    locations.extend(
        (0..chunks.len())
            .flat_map(|chunk| chunks[chunk].live.live_rows().map(move |row| (chunk, row))),
    );
    if !physical_order(chunks) {
        locations.sort_unstable_by_key(|&(i, row)| row_order(&chunks[i], row));
    }
    locations
}

/// 各块都是原始代（位次 = 段内起始行 + 行号）、按起始行先后排列且互不重叠时，按块序、块内行序收集的
/// 存活行已按位次升序，不必排序。
fn physical_order(chunks: &[Chunk]) -> bool {
    let mut end = 0;
    chunks.iter().all(|chunk| {
        let ok = chunk.generation == 0 && chunk.row_start >= end;
        end = chunk.row_start + chunk.live.len;
        ok
    })
}

fn row_order(chunk: &Chunk, row: usize) -> u64 {
    if chunk.generation == 0 {
        (chunk.row_start + row) as u64
    } else {
        chunk.orders[row]
    }
}

fn dynamic_rows<'a>(
    chunks: &'a [Chunk],
    locations: &[(usize, usize)],
) -> Vec<crate::filter::DynamicRow<'a>> {
    locations
        .iter()
        .map(|&(i, row)| crate::filter::DynamicRow {
            columns: &chunks[i].columns,
            meta: chunks[i].meta.as_ref().map(|m| &m[row]),
            row,
            sequence: Some(chunks[i].seqs[row]),
        })
        .collect()
}

impl std::ops::Deref for Chunk {
    type Target = ChunkData;
    fn deref(&self) -> &ChunkData {
        &self.data
    }
}

/// 判断本次新写入的列是否含空稠密向量（用于 0038 提示；仅检查本次新行，不受尾合并历史行影响）。
fn has_null_dense_vector(schema: &CollectionSchema, columns: &[ColumnData]) -> bool {
    schema.fields.iter().zip(columns).any(|(field, column)| {
        field.data_type == DataType::FloatVector && column.validity().is_some()
    })
}

/// 仅当 `publish_insert_shared` 遇到异常不对齐时的防御性回退：切出末尾 `base..` 行。
fn slice_decoded_tail(schema: &CollectionSchema, batch: &DecodedData, base: usize) -> DecodedData {
    let end = batch.seqs.len();
    let mut columns: Vec<ColumnData> = schema.fields.iter().map(ColumnData::empty).collect();
    for row in base..end {
        for (dst, src) in columns.iter_mut().zip(&batch.columns) {
            dst.push_row(src, row);
        }
    }
    DecodedData {
        seqs: batch.seqs[base..end].to_vec(),
        columns,
        meta: batch.meta.as_ref().map(|meta| meta[base..end].to_vec()),
    }
}

/// 块 ID 不因其他块的合并或发布移动；位次保留，检索的源序另由快照派生。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct RowRef {
    order: u64,
    chunk: usize,
    row: usize,
}

/// 各块（源名次, 代, 段内起始行, 行数）按块序给出时，按块序、块内行序收集的引用是否已按 Query 的排序键
/// `(源名次, 位次)` 严格升序：每块都是原始代（位次 = 起始行 + 行号），且相邻块的键区间前后相接、不重叠。
/// 成立时稳定排序不改变次序，前 k 条就是收集顺序的前 k 条。
fn presorted(chunks: impl Iterator<Item = (usize, u64, usize, usize)>) -> bool {
    let mut previous: Option<(usize, usize)> = None;
    for (rank, generation, start, rows) in chunks {
        if generation != 0 {
            return false;
        }
        if previous.is_some_and(|end| end > (rank, start)) {
            return false;
        }
        previous = Some((rank, start + rows));
    }
    true
}

#[derive(Debug)]
pub struct Collection {
    name: String,
    schema: CollectionSchema,
    pk_pos: usize,
    /// 第一个 FLOAT_VECTOR 字段；只有稀疏向量字段的集合没有。
    vector_pos: Option<usize>,
    chunks: BTreeMap<usize, Chunk>,
    next_chunk: usize,
    pk_index: PkMap<RowRef>,
    /// 下一个 `_seq`。auto_id 取所在行的 `_seq`（0004「决策」），因此 auto_id 不超过 `_seq`（0002 约束 4）。
    next_seq: u64,
    /// 按创建顺序。
    indexes: Vec<IndexSpec>,
    /// release 与索引变更时递增，使在途检索构建的稀疏倒排不再写回缓存（0030）。
    sparse_epoch: Arc<std::sync::atomic::AtomicU64>,
    /// release、load 与索引变更时递增，使在途的 HNSW 构建不再写回（0041 第 3 步）。
    graph_epoch: Arc<std::sync::atomic::AtomicU64>,
    load_state: LoadState,
    next_order: u64,
    persistent: Option<PersistentCollection>,
    memory_key: Option<Box<partition_key::MemoryKey>>,
    deleted: bool,
    /// schema 中的 BM25 function，写入时据此生成输出字段，检索时用同一分词器处理查询文本（0031）。
    bm25: Arc<[crate::schema::Bm25Function]>,
    /// 本次打开后是否已提示过空向量的互通限制（0038）。
    null_vector_warned: bool,
}

impl Collection {
    pub fn new(name: impl Into<String>, schema: CollectionSchema) -> Result<Self> {
        Self::new_in(name, schema, &|| Ok(None))
    }

    /// `database` 取所在数据库的 `timezone` 属性，只在没有偏移的字符串默认值需要时才调用。
    pub(crate) fn new_in(
        name: impl Into<String>,
        schema: CollectionSchema,
        database: &dyn Fn() -> Result<Option<String>>,
    ) -> Result<Self> {
        // 校验与归一化必须看到同一个数据库时区：两次各读一次时，并发的 AlterDatabase 会让它们分别看到
        // 改前与改后，报出改前改后都不会单独产生的错误。读取失败不记，直接向上返回。
        let seen: std::cell::RefCell<Option<Option<String>>> = std::cell::RefCell::new(None);
        let database = || -> Result<Option<String>> {
            if let Some(zone) = &*seen.borrow() {
                return Ok(zone.clone());
            }
            let zone = database()?;
            *seen.borrow_mut() = Some(zone.clone());
            Ok(zone)
        };
        schema.validate_with(&database)?;
        let schema = schema.normalized(&database)?;
        let pk_pos = schema
            .primary_position()
            .ok_or_else(|| EngineError::schema("schema has no primary key field"))?;
        let vector_pos = schema
            .fields
            .iter()
            .position(|f| f.data_type.is_dense_vector());
        let memory_key = schema
            .partition_key()
            .map(|_| partition_key::MemoryKey::new(&schema).map(Box::new))
            .transpose()?;
        let bm25 = schema.bm25_functions()?.into();
        Ok(Self {
            name: name.into(),
            schema,
            pk_pos,
            vector_pos,
            chunks: BTreeMap::new(),
            next_chunk: 0,
            pk_index: PkMap::default(),
            next_seq: 1,
            indexes: Vec::new(),
            sparse_epoch: Arc::default(),
            graph_epoch: Arc::default(),
            // 3.x：新建的 collection 没有索引定义，初始即为 loaded。
            load_state: LoadState::Loaded,
            next_order: 0,
            persistent: None,
            memory_key,
            deleted: false,
            bm25,
            null_vector_warned: false,
        })
    }

    pub(crate) fn attach_persistence(&mut self, persistent: PersistentCollection) {
        self.memory_key = None;
        self.persistent = Some(persistent);
    }

    pub(crate) fn persistent(&self) -> Option<&PersistentCollection> {
        self.persistent.as_ref()
    }

    pub(crate) fn persistent_mut(&mut self) -> Option<&mut PersistentCollection> {
        self.persistent.as_mut()
    }

    /// 首次启用分区时从既有列重建位置索引；状态锁内失败会封锁实例，磁盘格式不变。
    pub fn enable_partition_visibility(&mut self) -> Result<()> {
        use crate::storage::visibility::partitions::{PartitionRow, SourceKind};
        let chunks = &self.chunks;
        let pk_pos = self.pk_pos;
        let pk_type = self.schema.fields[pk_pos].data_type;
        let count = self.pk_index.len();
        let p = self.persistent.as_mut().ok_or_else(|| {
            EngineError::Storage("partition visibility requires persistence".into())
        })?;
        if p.visibility.is_partitioned() {
            return Ok(());
        }
        if p.manifest.partitions.len() != 1 || !p.manifest.partitions.contains_key("_default") {
            return Err(EngineError::Storage(
                "partition activation requires default-only source metadata".into(),
            ));
        }
        p.rebuild_partition_visibility(|p, mut visibility| {
            let frozen: HashMap<_, _> = p
                .pending_generations()
                .map(|generation| (generation.table.source(), &generation.table))
                .collect();
            visibility.reserve(pk_type, count);
            for &source in p.visibility.source_order() {
                let len = p
                    .visibility
                    .source_len(source)
                    .ok_or("source length missing at partition activation")?;
                let kind = if source == p.active.source {
                    SourceKind::Active
                } else if frozen.contains_key(&source) {
                    SourceKind::Frozen
                } else {
                    SourceKind::Immutable(0)
                };
                visibility
                    .register_source(source, len, kind)
                    .map_err(|error| error.to_string())?;
            }
            for chunk in chunks.values() {
                for row in 0..chunk.live.len {
                    let pk = pk_at(&chunk.columns[pk_pos], row);
                    let physical = chunk.row_start + row;
                    let eligible = if chunk.source == p.active.source {
                        p.active.position(&pk, physical).is_some()
                    } else if let Some(table) = frozen.get(&chunk.source) {
                        table.position(&pk, physical).is_some()
                    } else {
                        true
                    };
                    if eligible {
                        visibility
                            .load_candidate(
                                pk,
                                PartitionRow {
                                    partition: 0,
                                    location: crate::storage::visibility::RowLocation {
                                        source: chunk.source,
                                        row: physical,
                                        seq: chunk.seqs[row],
                                    },
                                },
                            )
                            .map_err(|error| error.to_string())?;
                    }
                }
            }
            for (pk, &seq) in &p.committed_deletes {
                visibility
                    .committed_delete(pk.clone(), seq)
                    .map_err(|error| error.to_string())?;
            }
            for (pk, seq) in p.active.delete_entries() {
                visibility
                    .load_pending_delete(p.active.source, pk.clone(), seq)
                    .map_err(|error| error.to_string())?;
            }
            for (&source, table) in &frozen {
                for (pk, seq) in table.delete_entries() {
                    visibility
                        .load_pending_delete(source, pk.clone(), seq)
                        .map_err(|error| error.to_string())?;
                }
            }
            let snapshot = visibility.snapshot(None);
            if snapshot.live_count != count
                || chunks.values().any(|chunk| {
                    (0..chunk.live.len).any(|row| {
                        snapshot.is_live(chunk.source, chunk.row_start + row)
                            != Some(chunk.live.get(row))
                    })
                })
            {
                return Err("partition activation changes global visibility".into());
            }
            Ok(visibility)
        })
        .map_err(EngineError::Storage)
    }

    pub(crate) fn mark_deleted(&mut self, deleted: bool) {
        self.deleted = deleted;
        if deleted {
            self.cancel_graph_builds();
        }
    }

    /// drop、改名、清空让这个实例上在途的图构建尽早退出（0041），不白跑到发布前复核才放弃。
    /// 不清空槽位：进行中的读请求仍可用快照里已有的图。
    pub(crate) fn cancel_graph_builds(&self) {
        self.graph_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    pub(crate) fn is_deleted(&self) -> bool {
        self.deleted
    }

    /// 清空后按重开路径重建的实例接续原实例：load 状态取原值（3.x 清空后原来 loaded 则重新 load），
    /// 持久化状态的计数与共享句柄见 [`PersistentCollection::continue_from`]。
    pub(crate) fn continue_after_truncate(&mut self, old: &Self) -> Result<()> {
        self.load_state = old.load_state;
        let missing = || EngineError::Storage("persistent state missing".to_owned());
        self.persistent
            .as_mut()
            .ok_or_else(missing)?
            .continue_from(old.persistent.as_ref().ok_or_else(missing)?)
            .map_err(EngineError::Storage)
    }

    pub(crate) fn from_recovered(
        name: &str,
        mut recovered: RecoveredCollection,
        dir: std::path::PathBuf,
    ) -> Result<Self> {
        let mut collection = Self::new(name, recovered.schema.clone())?;
        collection.next_seq = recovered.next_seq;
        let snapshot = recovered.visibility.snapshot();
        let data_sources = recovered
            .segments
            .iter()
            .map(|s| ((s.partition.clone(), s.relative_path.clone()), s.source))
            .collect();
        // 活行数已由恢复确定；一次预留避免建表时同时保留扩容前后的两张哈希表。
        collection.pk_index.reserve(
            collection.schema.fields[collection.pk_pos].data_type,
            snapshot.live_count,
        );
        // 已提交批只供读块使用；在登记前移交独占列，避免恢复时同时保留两份全量数据。
        for segment in std::mem::take(&mut recovered.segments) {
            if segment.norms.len() != segment.batches.len() {
                return Err(EngineError::Storage(
                    "recovered segment vector norms are incomplete".to_owned(),
                ));
            }
            let mut row = 0;
            for (batch, norms) in segment.batches.into_iter().zip(segment.norms) {
                let rows = batch.seqs.len();
                let live = (0..rows)
                    .map(|offset| {
                        snapshot
                            .is_live(segment.source, row + offset)
                            .ok_or_else(|| {
                                EngineError::Storage(
                                    "recovered segment visibility is incomplete".to_owned(),
                                )
                            })
                    })
                    .collect::<Result<Vec<_>>>()?;
                collection.append_recovered(
                    Piece { data: batch, norms },
                    0,
                    segment.source,
                    row,
                    live,
                    None,
                )?;
                row += rows;
            }
        }
        let active = &recovered.active_memtable;
        let base_order = collection.next_order;
        let mut row_start = 0;
        for batch in active.read_batches() {
            let live = (0..batch.seqs.len())
                .map(|row| {
                    snapshot
                        .is_live(active.source, row_start + row)
                        .ok_or_else(|| {
                            EngineError::Storage(
                                "recovered WAL visibility is incomplete".to_owned(),
                            )
                        })
                })
                .collect::<Result<Vec<_>>>()?;
            let orders = (0..batch.seqs.len())
                .map(|row| {
                    let pk = pk_at(&batch.columns[collection.pk_pos], row);
                    match active.position(&pk, row_start + row) {
                        Some(position) => base_order.checked_add(position).ok_or_else(|| {
                            EngineError::Storage("row order space exhausted".to_owned())
                        }),
                        None if !live[row] => Ok(0),
                        None => Err(EngineError::Storage(format!(
                            "live recovered WAL row {} has no memtable position",
                            row_start + row
                        ))),
                    }
                })
                .collect::<Result<Vec<_>>>()?;
            // segment 的批带来源缓冲区上的范数视图；活跃 WAL 直接共享 memtable 的不可变 Arc<DecodedData>（0051），
            // 范数照旧按批计算；恢复阶段 active_memtable 已完成尾合并，此处跳过 Collection::merge_tail 以保持 1:1 对齐。
            let norms = flat::row_norms(&batch.columns).into();
            collection.append_recovered_decoded(
                Arc::clone(batch),
                norms,
                recovered.next_wal_number,
                active.source,
                row_start,
                live,
                Some(orders),
                false,
            )?;
            row_start += batch.seqs.len();
        }
        collection.next_order = base_order
            .checked_add(active.next_position())
            .ok_or_else(|| EngineError::Storage("row order space exhausted".to_owned()))?;
        for spec in recovered.manifest.index_specs.values() {
            collection.indexes.push(crate::index::IndexSpec {
                field_name: spec.field_name.clone(),
                index_type: spec.index_type.clone(),
                metric_type: spec.metric_type.clone(),
                params: spec.build_params.clone(),
                search_params: spec.search_params.clone(),
            });
        }
        if !collection.indexes.is_empty() {
            collection.load_state = LoadState::Released;
        }
        collection.memory_key = None;
        collection.persistent = Some(PersistentCollection::recovered(
            dir,
            recovered,
            data_sources,
        ));
        Ok(collection)
    }

    fn append_recovered(
        &mut self,
        piece: Piece,
        generation: u64,
        source: SourceId,
        row_start: usize,
        live: Vec<bool>,
        orders: Option<Vec<u64>>,
    ) -> Result<()> {
        piece.check_vectors()?;
        let Piece {
            data: decoded,
            norms,
        } = piece;
        self.append_recovered_decoded(
            Arc::new(decoded),
            norms,
            generation,
            source,
            row_start,
            live,
            orders,
            generation != 0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn append_recovered_decoded(
        &mut self,
        decoded: Arc<DecodedData>,
        norms: FloatBuf,
        generation: u64,
        source: SourceId,
        row_start: usize,
        live: Vec<bool>,
        orders: Option<Vec<u64>>,
        merge: bool,
    ) -> Result<()> {
        let n = decoded.seqs.len();
        let mut vectors = 0;
        for column in &decoded.columns {
            if let ColumnData::FloatVector { dim, values } = column.values() {
                vectors += 1;
                if Some(values.len()) != n.checked_mul(*dim) {
                    return Err(EngineError::Storage(
                        "published vector values are incomplete".into(),
                    ));
                }
            }
        }
        if Some(norms.len()) != n.checked_mul(vectors) {
            return Err(EngineError::Storage(
                "published vector norms are incomplete".into(),
            ));
        }
        let orders = if let Some(orders) = orders {
            orders
        } else {
            let start = self.next_order;
            self.next_order = start
                .checked_add(n as u64)
                .ok_or_else(|| EngineError::Storage("row order space exhausted".to_owned()))?;
            (start..self.next_order).collect()
        };
        let chunk_index = self.next_chunk;
        self.next_chunk += 1;
        let ncols = decoded.columns.len();
        let chunk = Chunk {
            data: Arc::new(ChunkData {
                decoded,
                norms,
                orders,
                sparse: SparseCache::default(),
                graphs: GraphCache::default(),
                json_safe: JsonSafeCache::new(ncols),
            }),
            live: SourceBits::from_live(&live),
            global_live: None,
            generation,
            source,
            row_start,
            source_rank: 0,
        };
        for row in 0..n {
            if chunk.live.get(row) {
                let pk = pk_at(&chunk.columns[self.pk_pos], row);
                self.pk_index.insert(
                    pk,
                    RowRef {
                        order: chunk.orders[row],
                        chunk: chunk_index,
                        row,
                    },
                );
            }
        }
        self.chunks.insert(chunk_index, chunk);
        if merge {
            self.merge_tail();
        }
        Ok(())
    }

    fn clear_live(&mut self, at: RowRef) {
        match self.chunks.get_mut(&at.chunk) {
            Some(chunk) => chunk.live.set(at.row, false),
            // 主键只从仍在表中的块建立，合并与发布在同一次写锁内重映射它。
            None => unreachable!("live primary key refers to an existing block"),
        }
    }

    fn merge_tail(&mut self) {
        let limit = tail_merge_limit(&self.schema);
        loop {
            let mut tail = self.chunks.iter().rev();
            let Some((&right_id, right)) = tail.next() else {
                break;
            };
            let Some((&left_id, left)) = tail.next() else {
                break;
            };
            let left_len = left.live.len;
            if left.generation == 0
                || left.source != right.source
                || left.generation != right.generation
                || left.row_start + left_len != right.row_start
                || !crate::storage::memtable::mergeable(left_len, right.live.len, limit)
            {
                break;
            }
            let mut decoded = (*left.decoded).clone();
            for (dst, src) in decoded.columns.iter_mut().zip(&right.columns) {
                dst.append_column(src);
            }
            if let (Some(dst), Some(src)) = (&mut decoded.meta, &right.meta) {
                dst.extend_from_slice(src);
            }
            decoded.seqs.extend_from_slice(&right.seqs);
            let mut norms = left.norms.clone();
            norms.extend_from_slice(&right.norms);
            let mut orders = left.orders.clone();
            orders.extend_from_slice(&right.orders);
            let ncols = decoded.columns.len();
            let live: Vec<_> = (0..left_len)
                .map(|row| left.live.get(row))
                .chain((0..right.live.len).map(|row| right.live.get(row)))
                .collect();
            let merged = Chunk {
                data: Arc::new(ChunkData {
                    decoded: Arc::new(decoded),
                    norms,
                    orders,
                    sparse: SparseCache::default(),
                    graphs: GraphCache::default(),
                    json_safe: JsonSafeCache::new(ncols),
                }),
                live: SourceBits::from_live(&live),
                global_live: None,
                generation: left.generation,
                source: left.source,
                row_start: left.row_start,
                source_rank: 0,
            };
            // 稳定块 ID 不搬动后续数据源；只重映射参与拼接的主键引用。
            for row in 0..merged.live.len {
                let pk = pk_at(&merged.columns[self.pk_pos], row);
                if let Some(at) = self.pk_index.get_mut(&pk)
                    && at.chunk == right_id
                {
                    at.chunk = left_id;
                    at.row += left_len;
                }
            }
            self.chunks.remove(&right_id);
            self.chunks.insert(left_id, merged);
        }
    }

    /// 同一次状态写锁内转换读取映射与持久化位图；列与范数在锁外已构建完成。
    pub(crate) fn publish_generation(
        &mut self,
        generation: &Arc<crate::storage::runtime::FrozenGeneration>,
        manifest: crate::storage::manifest::Manifest,
        mapping: &[Option<usize>],
        pieces: Vec<Piece>,
        retry_manifest: bool,
    ) -> Result<()> {
        let old_source = generation.table.source();
        let ids: Vec<_> = self
            .chunks
            .iter()
            .filter(|(_, c)| c.source == old_source)
            .map(|(&id, _)| id)
            .collect();
        // 新块与分区 flush、compaction 一样从 `next_chunk` 连续分配，同源块的 ID 顺序即 `row_start` 顺序。
        let first = self.next_chunk;
        let prepared = (|| -> Result<_> {
            let rows = piece_rows(&pieces)?;
            first
                .checked_add(pieces.len())
                .ok_or_else(|| EngineError::Storage("read chunk ID space exhausted".into()))?;
            let mut orders = vec![0; rows];
            let mut live = vec![false; rows];
            let mut seen = vec![false; rows];
            let mut physical_rows = 0;
            let mut refs = Vec::with_capacity(rows);
            let mut source_rows = Vec::with_capacity(mapping.len());
            for &id in &ids {
                let chunk = &self.chunks[&id];
                if chunk.row_start != physical_rows {
                    return Err(EngineError::Storage(
                        "frozen read blocks are not contiguous".into(),
                    ));
                }
                for row in 0..chunk.live.len {
                    let global_row = chunk.row_start + row;
                    source_rows.push((pk_at(&chunk.columns[self.pk_pos], row), global_row));
                    let target = mapping.get(global_row).ok_or_else(|| {
                        EngineError::Storage("frozen read mapping is incomplete".into())
                    })?;
                    if let Some(target) = *target {
                        if target >= rows || seen[target] {
                            return Err(EngineError::Storage(
                                "frozen read mapping has invalid targets".into(),
                            ));
                        }
                        let (piece, at) = piece_of(target);
                        let data = &pieces[piece].data;
                        let pk = pk_at(&chunk.columns[self.pk_pos], row);
                        if chunk.seqs[row] != data.seqs[at]
                            || pk != pk_at(&data.columns[self.pk_pos], at)
                        {
                            return Err(EngineError::Storage(
                                "published data does not match frozen rows".into(),
                            ));
                        }
                        seen[target] = true;
                        orders[target] = chunk.orders[row];
                        live[target] = chunk.live.get(row);
                        if live[target] {
                            let reference = self.pk_index.get(&pk).ok_or_else(|| {
                                EngineError::Storage(
                                    "live frozen row has no primary reference".into(),
                                )
                            })?;
                            if reference.chunk != id || reference.row != row {
                                return Err(EngineError::Storage(
                                    "live frozen primary reference does not match".into(),
                                ));
                            }
                            refs.push((
                                pk,
                                RowRef {
                                    order: orders[target],
                                    chunk: first + piece,
                                    row: at,
                                },
                            ));
                        }
                    } else if chunk.live.get(row) {
                        return Err(EngineError::Storage(
                            "published mapping omits a live frozen row".into(),
                        ));
                    }
                }
                physical_rows += chunk.live.len;
            }
            if mapping.len() != physical_rows || seen.iter().any(|value| !value) {
                return Err(EngineError::Storage(
                    "published mapping does not cover frozen physical rows".into(),
                ));
            }
            Ok((rows, orders, live, refs, source_rows))
        })();
        let (rows, orders, live, refs, source_rows) = match prepared {
            Ok(value) => value,
            Err(error) => {
                if let Some(persistent) = self.persistent.as_mut() {
                    persistent.poison();
                }
                return Err(error);
            }
        };
        let persistent = self
            .persistent
            .as_mut()
            .ok_or_else(|| EngineError::Storage("persistent state missing".into()))?;
        let source = match persistent.publish(
            generation,
            manifest,
            mapping,
            rows,
            &source_rows,
            retry_manifest,
        ) {
            Ok(source) => source,
            Err(reason) => {
                persistent.poison();
                return Err(EngineError::Storage(reason));
            }
        };
        for &id in &ids {
            self.chunks.remove(&id);
        }
        self.next_chunk = first + pieces.len();
        let mut row_start = 0;
        for (offset, piece) in pieces.into_iter().enumerate() {
            let range = row_start..row_start + piece.rows();
            row_start = range.end;
            let chunk = committed_chunk(
                piece,
                orders[range.clone()].to_vec(),
                SourceBits::from_live(&live[range.clone()]),
                source,
                range.start,
            );
            self.chunks.insert(first + offset, chunk);
        }
        for (pk, at) in refs {
            self.pk_index.insert(pk, at);
        }
        Ok(())
    }

    pub(crate) fn publish_partitioned_generation(
        &mut self,
        generation: &Arc<crate::storage::runtime::FrozenGeneration>,
        manifest: crate::storage::manifest::Manifest,
        mut publication: crate::storage::runtime::PartitionFlushOutcome,
        retry: bool,
    ) -> Result<()> {
        let old = generation.table.source();
        let ids: Vec<_> = self
            .chunks
            .iter()
            .filter(|(_, chunk)| chunk.source == old)
            .map(|(&id, _)| id)
            .collect();
        let p = self
            .persistent
            .as_ref()
            .ok_or_else(|| EngineError::Storage("persistent state missing".into()))?;
        let ordered: Vec<_> = manifest
            .partition_order
            .iter()
            .filter_map(|name| p.partitions.id(name))
            .collect();
        publication
            .data
            .sort_by_key(|data| ordered.iter().position(|id| *id == data.id));
        let prepared = (|| -> Result<_> {
            let sizes = publication
                .data
                .iter()
                .map(|data| piece_rows(&data.pieces))
                .collect::<Result<Vec<_>>>()?;
            if sizes.contains(&0) {
                return Err(EngineError::Storage(
                    "published partition data is empty".into(),
                ));
            }
            if publication
                .data
                .iter()
                .any(|data| !ordered.contains(&data.id))
            {
                return Err(EngineError::Storage(
                    "published partition is not registered".into(),
                ));
            }
            let mut seen: Vec<_> = sizes.iter().map(|&n| vec![false; n]).collect();
            let mut orders: Vec<_> = sizes.iter().map(|&n| vec![0; n]).collect();
            let mut offset = 0;
            for &id in &ids {
                let chunk = &self.chunks[&id];
                if chunk.row_start != offset {
                    return Err(EngineError::Storage(
                        "frozen partition blocks are not contiguous".into(),
                    ));
                }
                for row in 0..chunk.live.len {
                    let physical = offset + row;
                    let pk = pk_at(&chunk.columns[self.pk_pos], row);
                    let target = publication.mapping.get(physical).ok_or_else(|| {
                        EngineError::Storage("frozen partition mapping missing".into())
                    })?;
                    if let Some((part, target)) = target {
                        let index = publication
                            .data
                            .iter()
                            .position(|data| data.id == *part)
                            .ok_or_else(|| {
                                EngineError::Storage("published partition data missing".into())
                            })?;
                        if *target >= sizes[index] || seen[index][*target] {
                            return Err(EngineError::Storage(
                                "published partition data differs from frozen row".into(),
                            ));
                        }
                        let (piece, at) = piece_of(*target);
                        let data = &publication.data[index].pieces[piece].data;
                        if data.seqs[at] != chunk.seqs[row]
                            || pk_at(&data.columns[self.pk_pos], at) != pk
                        {
                            return Err(EngineError::Storage(
                                "published partition data differs from frozen row".into(),
                            ));
                        }
                        seen[index][*target] = true;
                        orders[index][*target] = chunk.orders[row];
                        if chunk.live.get(row)
                            && self
                                .pk_index
                                .get(&pk)
                                .is_none_or(|at| at.chunk != id || at.row != row)
                        {
                            return Err(EngineError::Storage(
                                "frozen partition primary reference differs".into(),
                            ));
                        }
                    } else if chunk.live.get(row) {
                        return Err(EngineError::Storage(
                            "partition publication omits a global live row".into(),
                        ));
                    }
                }
                offset += chunk.live.len;
            }
            if offset != publication.mapping.len()
                || seen.iter().any(|bits| bits.iter().any(|live| !*live))
            {
                return Err(EngineError::Storage(
                    "partition publication mapping is incomplete".into(),
                ));
            }
            let pieces = publication
                .data
                .iter()
                .try_fold(0_usize, |total, data| total.checked_add(data.pieces.len()));
            pieces
                .and_then(|pieces| self.next_chunk.checked_add(pieces))
                .ok_or_else(|| EngineError::Storage("read chunk ID space exhausted".into()))?;
            Ok(orders)
        })();
        let orders = match prepared {
            Ok(value) => value,
            Err(error) => {
                if let Some(p) = self.persistent.as_mut() {
                    p.poison();
                }
                return Err(error);
            }
        };
        let source_chunks: Vec<&Chunk> = ids.iter().map(|id| &self.chunks[id]).collect();
        let pk_pos = self.pk_pos;
        let p = self
            .persistent
            .as_mut()
            .ok_or_else(|| EngineError::Storage("persistent state missing".into()))?;
        let targets = match p.publish_partitioned(
            generation,
            manifest,
            &publication,
            &source_chunks,
            pk_pos,
            retry,
        ) {
            Ok(value) => value,
            Err(error) => {
                p.poison();
                return Err(EngineError::Storage(error));
            }
        };
        let snapshot = p.visibility.snapshot();
        let built = (|| -> Result<_> {
            let mut built = Vec::new();
            for (data, orders) in publication.data.into_iter().zip(orders) {
                let source = targets
                    .iter()
                    .find(|(id, _)| *id == data.id)
                    .map(|(_, source)| *source)
                    .ok_or_else(|| {
                        EngineError::Storage("published partition source missing".into())
                    })?;
                let live = snapshot.source_bits(source).cloned().ok_or_else(|| {
                    EngineError::Storage("published partition bitmap missing".into())
                })?;
                if live.len != orders.len() {
                    return Err(EngineError::Storage(
                        "published partition bitmap length differs".into(),
                    ));
                }
                let mut row_start = 0;
                for piece in data.pieces {
                    let range = row_start..row_start + piece.rows();
                    row_start = range.end;
                    let bits: Vec<_> = range.clone().map(|row| live.get(row)).collect();
                    built.push(committed_chunk(
                        piece,
                        orders[range.clone()].to_vec(),
                        SourceBits::from_live(&bits),
                        source,
                        range.start,
                    ));
                }
            }
            Ok(built)
        })();
        let built = match built {
            Ok(value) => value,
            Err(error) => {
                if let Some(p) = self.persistent.as_mut() {
                    p.poison();
                }
                return Err(error);
            }
        };
        for id in ids {
            self.chunks.remove(&id);
        }
        let first = self.next_chunk;
        self.next_chunk += built.len();
        for (offset, chunk) in built.into_iter().enumerate() {
            let id = first + offset;
            for row in chunk.live.live_rows() {
                self.pk_index.insert(
                    pk_at(&chunk.columns[self.pk_pos], row),
                    RowRef {
                        chunk: id,
                        row,
                        order: chunk.orders[row],
                    },
                );
            }
            self.chunks.insert(id, chunk);
        }
        Ok(())
    }

    pub(crate) fn publish_partition_drop(&mut self, name: &str, partition: u32) -> Result<()> {
        use crate::storage::visibility::partitions::SourceReplacement;
        let p = self
            .persistent
            .as_mut()
            .ok_or_else(|| EngineError::Storage("persistent state missing".into()))?;
        let sources: std::collections::HashSet<_> = p
            .data_sources
            .iter()
            .filter(|((part, _), _)| part == name)
            .map(|(_, source)| *source)
            .collect();
        let mut inputs = Vec::new();
        for &source in &sources {
            let mut rows = Vec::new();
            for chunk in self.chunks.values().filter(|c| c.source == source) {
                if chunk.row_start != rows.len() {
                    return Err(EngineError::Storage(
                        "drop source blocks are not contiguous".into(),
                    ));
                }
                for row in 0..chunk.seqs.len() {
                    rows.push((
                        crate::storage::compaction::primary(chunk, self.pk_pos, row)?,
                        chunk.row_start + row,
                        None,
                    ));
                }
            }
            inputs.push(SourceReplacement { source, rows });
        }
        p.visibility
            .drop_partition_sources(partition, &inputs)
            .map_err(EngineError::Storage)?;
        p.data_sources.retain(|(part, _), _| part != name);
        p.partition_cleanup = true;
        self.chunks
            .retain(|_, chunk| !sources.contains(&chunk.source));
        let visible = p.visibility.snapshot();
        self.pk_index.clear();
        for (&id, chunk) in &mut self.chunks {
            let bits = visible
                .source_bits(chunk.source)
                .ok_or_else(|| EngineError::Storage("drop source bitmap missing".into()))?;
            chunk.live = bits
                .slice(chunk.row_start, chunk.seqs.len())
                .ok_or_else(|| EngineError::Storage("drop source rows missing".into()))?;
            for row in 0..chunk.seqs.len() {
                if chunk.live.get(row) {
                    let pk = crate::storage::compaction::primary(chunk, self.pk_pos, row)?;
                    self.pk_index.insert(
                        pk,
                        RowRef {
                            chunk: id,
                            row,
                            order: chunk.orders[row],
                        },
                    );
                }
            }
        }
        Ok(())
    }

    pub(crate) fn compaction_view(&self) -> Result<Option<crate::storage::compaction::View>> {
        use crate::storage::compaction::{Input, View};
        let p = self
            .persistent
            .as_ref()
            .ok_or_else(|| EngineError::Storage("persistent state missing".into()))?;
        if self.deleted || !p.can_compact().map_err(EngineError::Storage)? {
            return Ok(None);
        }
        let mut inputs = Vec::new();
        for (partition, files) in &p.manifest.partitions {
            for relative in &files.data_files {
                let source = *p
                    .data_sources
                    .get(&(partition.clone(), relative.clone()))
                    .ok_or_else(|| EngineError::Storage("manifest read source missing".into()))?;
                let rank = p
                    .visibility
                    .source_order()
                    .iter()
                    .position(|id| *id == source)
                    .ok_or_else(|| EngineError::Storage("manifest source rank missing".into()))?;
                let chunks = self
                    .chunks
                    .values()
                    .filter(|c| c.source == source)
                    .cloned()
                    .collect();
                inputs.push(Input {
                    partition: partition.clone(),
                    relative: relative.clone(),
                    source,
                    rank,
                    chunks,
                });
            }
        }
        Ok(Some(View {
            dir: p.dir.clone(),
            schema: self.schema.clone(),
            manifest: p.manifest.clone(),
            pins: p.pinned_files.clone(),
            inputs,
            sync_inherited: !p.inherited_synced(),
        }))
    }

    pub(crate) fn compaction_deletes(
        &self,
        inputs: &[crate::storage::compaction::Input],
    ) -> Result<HashMap<Pk, u64>> {
        let p = self
            .persistent
            .as_ref()
            .ok_or_else(|| EngineError::Storage("persistent state missing".into()))?;
        let mut deletes = HashMap::new();
        for input in inputs {
            for chunk in &input.chunks {
                for row in 0..chunk.seqs.len() {
                    let pk = crate::storage::compaction::primary(chunk, self.pk_pos, row)?;
                    if let Some(&seq) = p.committed_deletes.get(&pk) {
                        deletes.insert(pk, seq);
                    }
                }
            }
        }
        Ok(deletes)
    }

    pub(crate) fn validate_compaction(
        &self,
        prepared: &crate::storage::compaction::Prepared,
    ) -> Result<()> {
        let mut seen = prepared
            .outputs
            .iter()
            .map(|o| piece_rows(&o.pieces).map(|rows| vec![false; rows]))
            .collect::<Result<Vec<_>>>()?;
        for (i, input) in prepared.inputs.iter().enumerate() {
            let current: Vec<_> = self
                .chunks
                .iter()
                .filter(|(_, c)| c.source == input.source)
                .collect();
            let mut physical = 0;
            for (&id, chunk) in current {
                if chunk.row_start != physical {
                    return Err(EngineError::Storage(
                        "compaction source blocks changed".into(),
                    ));
                }
                for row in 0..chunk.seqs.len() {
                    let pk = crate::storage::compaction::primary(chunk, self.pk_pos, row)?;
                    let target = prepared
                        .mapping
                        .get(i)
                        .and_then(|v| v.get(physical + row))
                        .ok_or_else(|| EngineError::Storage("compaction mapping missing".into()))?;
                    if let Some(target) = target {
                        let output = prepared.outputs.get(target.output).ok_or_else(|| {
                            EngineError::Storage("compaction output missing".into())
                        })?;
                        let marked = seen
                            .get_mut(target.output)
                            .and_then(|s| s.get_mut(target.row))
                            .ok_or_else(|| {
                                EngineError::Storage("compaction target out of range".into())
                            })?;
                        let (piece, at) = piece_of(target.row);
                        let data = &output.pieces[piece].data;
                        let output_pk = match data.columns.get(self.pk_pos) {
                            Some(ColumnData::Int64(v)) => v.get(at).copied().map(Pk::Int64),
                            Some(ColumnData::VarChar(v)) => v.get(at).cloned().map(Pk::VarChar),
                            _ => None,
                        };
                        if *marked
                            || data.seqs.get(at) != Some(&chunk.seqs[row])
                            || output_pk.as_ref() != Some(&pk)
                        {
                            return Err(EngineError::Storage(
                                "compaction data mapping differs from input".into(),
                            ));
                        }
                        *marked = true;
                        if chunk.live.get(row)
                            && self
                                .pk_index
                                .get(&pk)
                                .is_none_or(|at| at.chunk != id || at.row != row)
                        {
                            return Err(EngineError::Storage(
                                "compaction live primary reference missing".into(),
                            ));
                        }
                    } else if chunk.live.get(row) {
                        return Err(EngineError::Storage("compaction drops a live row".into()));
                    }
                }
                physical += chunk.seqs.len();
            }
            if physical != prepared.mapping[i].len() {
                return Err(EngineError::Storage(
                    "compaction source row count changed".into(),
                ));
            }
        }
        if seen.iter().flatten().any(|v| !v) {
            return Err(EngineError::Storage(
                "compaction output not fully mapped".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn publish_compaction(
        &mut self,
        prepared: &mut crate::storage::compaction::Prepared,
        manifest: crate::storage::manifest::Manifest,
        threshold: Option<u64>,
        durability_error: Option<String>,
    ) -> Result<()> {
        use crate::storage::visibility::CompactionRow;
        self.validate_compaction(prepared)?;
        let p = self
            .persistent
            .as_ref()
            .ok_or_else(|| EngineError::Storage("persistent state missing".into()))?;
        if p.poisoned() {
            return Err(EngineError::Storage(
                "collection was poisoned during compaction".into(),
            ));
        }
        let ids = p
            .compaction_sources(prepared.outputs.len())
            .map_err(EngineError::Storage)?;
        // 各输出的块从 `next_chunk` 起按输出、块序连续分配；输出内行号 r 在其首块之后第 r / CHUNK_ROWS 块。
        let end = prepared
            .outputs
            .iter()
            .try_fold(self.next_chunk, |end, output| {
                end.checked_add(output.pieces.len())
            })
            .ok_or_else(|| EngineError::Storage("read block ID exhausted".into()))?;
        let mut first_chunk = Vec::with_capacity(prepared.outputs.len());
        let mut next = self.next_chunk;
        for output in &prepared.outputs {
            first_chunk.push(next);
            next += output.pieces.len();
        }
        let mut live: Vec<_> = prepared
            .outputs
            .iter()
            .map(|o| vec![false; o.rows()])
            .collect();
        let mut refs = Vec::new();
        let mut physical_rows = Vec::new();
        for (i, input) in prepared.inputs.iter().enumerate() {
            let mut rows = Vec::with_capacity(prepared.mapping[i].len());
            for chunk in self.chunks.values().filter(|c| c.source == input.source) {
                for row in 0..chunk.seqs.len() {
                    let pk = crate::storage::compaction::primary(chunk, self.pk_pos, row)?;
                    let target = prepared.mapping[i][chunk.row_start + row];
                    if let Some(t) = target
                        && chunk.live.get(row)
                    {
                        live[t.output][t.row] = true;
                        let (piece, at) = piece_of(t.row);
                        refs.push((
                            pk.clone(),
                            RowRef {
                                chunk: first_chunk[t.output] + piece,
                                row: at,
                                order: t.row as u64,
                            },
                        ));
                    }
                    rows.push(CompactionRow {
                        pk,
                        seq: chunk.seqs[row],
                        target: target.map(|t| (ids[t.output], t.row)),
                    });
                }
            }
            physical_rows.push((input.source, rows));
        }
        self.persistent
            .as_mut()
            .ok_or_else(|| EngineError::Storage("persistent state missing".into()))?
            .publish_compaction(
                prepared,
                manifest,
                &ids,
                &physical_rows,
                threshold,
                durability_error,
            )
            .map_err(EngineError::Storage)?;
        self.chunks
            .retain(|_, c| !prepared.inputs.iter().any(|i| i.source == c.source));
        let mut id = self.next_chunk;
        for (i, output) in prepared.outputs.drain(..).enumerate() {
            let mut row_start = 0;
            for piece in output.pieces {
                let range = row_start..row_start + piece.rows();
                row_start = range.end;
                // 位次即输出内的行号，与切块前相同（0047 不变量 3）。
                let orders = (range.start as u64..range.end as u64).collect();
                let chunk = committed_chunk(
                    piece,
                    orders,
                    SourceBits::from_live(&live[i][range.clone()]),
                    ids[i],
                    range.start,
                );
                self.chunks.insert(id, chunk);
                id += 1;
            }
        }
        self.next_chunk = end;
        for (pk, at) in refs {
            self.pk_index.insert(pk, at);
        }
        Ok(())
    }

    /// 回收（0056）是否适用：BM25 与稀疏检索的统计、坏行报错都按文件的物理行定义；存在 3.x 无法构建的索引
    /// 定义时，重写会删掉 3.x 的索引文件，使原本能 load 的集合报错。
    fn reclaim_supported(&self) -> bool {
        self.bm25.is_empty()
            && !self
                .schema
                .fields
                .iter()
                .any(|f| f.data_type.is_sparse_vector())
            && !self.indexes.iter().any(|spec| {
                self.schema
                    .fields
                    .iter()
                    .filter(|f| f.name == spec.field_name)
                    .any(|f| {
                        crate::index::unbuildable(spec, f).is_some()
                            || crate::index::unbuildable_metric(spec, f).is_some()
                    })
            })
    }

    /// 回收的粗判：有没有失效行数达到阈值的已提交文件。门闩不满足时为 `None`。
    pub(crate) fn reclaim_probe(
        &self,
        policy: crate::storage::reclaim::Policy,
    ) -> Result<Option<bool>> {
        let p = self
            .persistent
            .as_ref()
            .ok_or_else(|| EngineError::Storage("persistent state missing".into()))?;
        if !self.reclaim_supported() {
            return Ok(Some(false));
        }
        if !p.can_compact().map_err(EngineError::Storage)? {
            return Ok(None);
        }
        let mut counts: HashMap<SourceId, (usize, usize)> =
            p.data_sources.values().map(|&id| (id, (0, 0))).collect();
        for chunk in self.chunks.values() {
            if let Some((dead, rows)) = counts.get_mut(&chunk.source) {
                let n = chunk.data.seqs.len();
                *dead += n - chunk.live_rows();
                *rows += n;
            }
        }
        Ok(Some(
            counts
                .values()
                .any(|&(dead, rows)| policy.reached(dead, rows)),
        ))
    }

    /// 回收的读视图；门闩不满足时为 `None`，集合不适用时没有输入。
    pub(crate) fn reclaim_view(&self) -> Result<Option<crate::storage::compaction::View>> {
        let mut view = self.compaction_view()?;
        if let Some(view) = &mut view
            && !self.reclaim_supported()
        {
            view.inputs.clear();
        }
        Ok(view)
    }

    /// 各行是否有序号更大的已提交删除。未提交的删除不算：崩溃后它可能丢失。
    pub(crate) fn committed_deleted(
        &self,
        rows: &[crate::storage::reclaim::Row],
    ) -> Result<Vec<bool>> {
        let p = self
            .persistent
            .as_ref()
            .ok_or_else(|| EngineError::Storage("persistent state missing".into()))?;
        Ok(rows
            .iter()
            .map(|(_, pk, seq)| p.committed_deletes.get(pk).is_some_and(|at| at > seq))
            .collect())
    }

    /// 提交前重验的一批：输入仍是准备时的那些块，`range` 内去掉的行仍有已提交删除，存活行的主键引用完整。
    /// 这些条件在发布时不成立会使集合不可用，所以先在替换 manifest 之前查。
    pub(crate) fn check_reclaim(
        &self,
        input: &crate::storage::compaction::Input,
        mapping: &crate::storage::reclaim::Mapping,
        range: std::ops::Range<usize>,
    ) -> Result<()> {
        let changed = |reason: &str| EngineError::Storage(reason.to_owned());
        let p = self
            .persistent
            .as_ref()
            .ok_or_else(|| changed("persistent state missing"))?;
        let current = self.reclaim_chunks(input)?;
        for (id, chunk) in current {
            let rows = chunk.row_start..chunk.row_start + chunk.data.seqs.len();
            for physical in rows.start.max(range.start)..rows.end.min(range.end) {
                let row = physical - chunk.row_start;
                let pk = crate::storage::compaction::primary(chunk, self.pk_pos, row)?;
                if mapping.target.get(physical).is_none() {
                    if chunk.live.get(row)
                        || p.committed_deletes
                            .get(&pk)
                            .is_none_or(|seq| *seq <= chunk.data.seqs[row])
                    {
                        return Err(changed("reclaim drops a row without a committed delete"));
                    }
                } else if chunk.live.get(row)
                    && self
                        .pk_index
                        .get(&pk)
                        .is_none_or(|at| at.chunk != id || at.row != row)
                {
                    return Err(changed("reclaim live primary reference missing"));
                }
            }
        }
        Ok(())
    }

    /// `input` 来源当前的块；与准备时的块不是同一份数据时报错。
    fn reclaim_chunks(
        &self,
        input: &crate::storage::compaction::Input,
    ) -> Result<Vec<(usize, &Chunk)>> {
        let current: Vec<_> = self
            .chunks
            .iter()
            .filter(|(_, c)| c.source == input.source)
            .map(|(id, c)| (*id, c))
            .collect();
        if current.len() != input.chunks.len()
            || current.iter().zip(&input.chunks).any(|((_, now), then)| {
                now.row_start != then.row_start
                    || !Arc::ptr_eq(&now.data.decoded, &then.data.decoded)
            })
        {
            return Err(EngineError::Storage("reclaim source blocks changed".into()));
        }
        Ok(current)
    }

    pub(crate) fn has_sparse_indexes(&self) -> bool {
        self.pk_index.is_sparse()
            || self
                .persistent
                .as_ref()
                .is_some_and(|p| p.visibility.is_sparse())
    }

    /// 大量行被回收之后归还主键表的空置容量：每张表按曾有过的最多主键数保留桶，百万主键约 70 MiB。
    pub(crate) fn shrink_sparse_indexes(&mut self) {
        self.pk_index.shrink_sparse();
        if let Some(p) = &mut self.persistent {
            p.visibility.shrink_sparse();
        }
    }

    #[cfg(all(test, feature = "fault-injection"))]
    pub(crate) fn index_capacities(&self) -> [usize; 2] {
        [
            self.pk_index.capacity(),
            self.persistent
                .as_ref()
                .map_or(0, |p| p.visibility.index_capacity()),
        ]
    }

    /// 发布回收结果。`pieces` 是锁外构造好的输出块（存活位与来源号待填）；写锁内只搬运最新的存活位、
    /// 分配块号与来源号、原位改主键位置，不复制主键，也不重做与状态无关的校验。
    pub(crate) fn publish_reclaim(
        &mut self,
        prepared: &crate::storage::compaction::Prepared,
        mapping: &crate::storage::reclaim::Mapping,
        mut pieces: Vec<Chunk>,
        manifest: crate::storage::manifest::Manifest,
        durability_error: Option<String>,
    ) -> Result<()> {
        let invalid = |reason: &str| EngineError::Storage(reason.to_owned());
        let [input] = prepared.inputs.as_slice() else {
            return Err(invalid("reclaim expects one input"));
        };
        let p = self
            .persistent
            .as_ref()
            .ok_or_else(|| invalid("persistent state missing"))?;
        if p.poisoned() {
            return Err(invalid("collection was poisoned during compaction"));
        }
        let new = if pieces.is_empty() {
            None
        } else {
            p.compaction_sources(1)
                .map_err(EngineError::Storage)?
                .first()
                .copied()
        };
        let first = self.next_chunk;
        let end = first
            .checked_add(pieces.len())
            .ok_or_else(|| invalid("read block ID exhausted"))?;
        let old: Vec<(usize, SourceBits)> = self
            .reclaim_chunks(input)?
            .into_iter()
            .map(|(id, chunk)| (id, chunk.live.clone()))
            .collect();
        let pk_pos = self.pk_pos;
        let mut live = 0;
        let mut kept = mapping.kept.iter().map(|row| *row as usize);
        let mut block = 0;
        for (index, piece) in pieces.iter_mut().enumerate() {
            let keys = &piece.data.columns[pk_pos];
            let mut bits = vec![false; piece.data.seqs.len()];
            for (row, bit) in bits.iter_mut().enumerate() {
                let physical = kept
                    .next()
                    .ok_or_else(|| invalid("reclaim mapping is incomplete"))?;
                while physical >= input.chunks[block].row_start + old[block].1.len {
                    block += 1;
                }
                let from = physical - input.chunks[block].row_start;
                if !old[block].1.get(from) {
                    continue;
                }
                *bit = true;
                live += 1;
                let at = keys
                    .pk_ref(row)
                    .and_then(|pk| self.pk_index.get_mut_ref(pk))
                    .filter(|at| at.chunk == old[block].0 && at.row == from)
                    .ok_or_else(|| invalid("reclaim live primary reference missing"))?;
                *at = RowRef {
                    order: (piece.row_start + row) as u64,
                    chunk: first + index,
                    row,
                };
            }
            piece.live = SourceBits::from_live(&bits);
            piece.source = new.ok_or_else(|| invalid("reclaim target source missing"))?;
        }
        if kept.next().is_some()
            || live != old.iter().map(|(_, bits)| bits.count_live()).sum::<usize>()
        {
            return Err(invalid("reclaim drops a live row"));
        }
        let rows = input.chunks.iter().flat_map(|chunk| {
            let keys = &chunk.data.columns[pk_pos];
            (0..chunk.data.seqs.len()).filter_map(move |row| keys.pk_ref(row))
        });
        self.persistent
            .as_mut()
            .ok_or_else(|| invalid("persistent state missing"))?
            .publish_reclaim(prepared, manifest, new, rows, mapping, durability_error)
            .map_err(EngineError::Storage)?;
        for (id, _) in &old {
            self.chunks.remove(id);
        }
        self.chunks.extend((first..end).zip(pieces));
        self.next_chunk = end;
        Ok(())
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn schema(&self) -> &CollectionSchema {
        &self.schema
    }

    /// AlterCollection 在 `schema.json` 替换之后发布；已取得的读快照保留各自的副本。
    pub(crate) fn set_properties(&mut self, properties: Vec<(String, String)>) {
        self.schema.properties = properties;
    }

    /// 去重后的存活行数。不检查 load 状态（3.x 的 `num_entities`）。
    pub fn count(&self) -> usize {
        self.pk_index.len()
    }

    pub fn load_state(&self) -> LoadState {
        self.load_state
    }

    /// 3.x：已 loaded 时直接返回；否则为有行的已提交 segment 建索引，建不成就保持 released。
    /// 只有 WAL 的数据不触发，load 之后新提交的 segment 要等 release 后再次 load 才判定。
    pub fn load(&mut self) -> Result<()> {
        // 懒打开返回句柄后可能被并发 drop 退役；不得再读取旧目录的侧车元数据。
        if self.deleted {
            return Err(EngineError::CollectionNotFound(self.name.clone()));
        }
        if self.load_state == LoadState::Loaded {
            return Ok(());
        }
        for spec in &self.indexes {
            let Some(field) = self
                .schema
                .fields
                .iter()
                .find(|f| f.name == spec.field_name)
            else {
                continue;
            };
            // 3.x 在逐 segment 建索引之前、不论有没有数据都校验稀疏字段的定义。
            if field.data_type.is_sparse_vector() {
                crate::index::check_sparse_config(
                    field,
                    &spec.index_type,
                    &spec.metric_type,
                    &spec.params,
                    &spec.search_params,
                )?;
                continue;
            }
            if let Some(error) = crate::index::unbuildable(spec, field)
                && self.has_committed_rows()?
            {
                return Err(error);
            }
            if let Some(error) = crate::index::unbuildable_metric(spec, field)
                && self.has_committed_rows_without_sidecar(spec)?
            {
                return Err(error);
            }
        }
        self.invalidate_graphs();
        self.load_state = LoadState::Loaded;
        Ok(())
    }

    /// 已 load 的持久化 collection 上，每个 HNSW 定义（稠密 FLOAT_VECTOR 字段、度量与参数可用）在每个行数
    /// 不低于 [`crate::graph_build::MIN_GRAPH_ROWS`]、尚无图的已提交段上产生一个构建任务（0041 第 3 步）。
    /// 参数无法解析时不建图，该字段一直走 FLAT。
    pub(crate) fn graph_tasks(
        &self,
        handle: &std::sync::Weak<crate::lock_order::RwLock<Collection, 5>>,
    ) -> Vec<crate::graph_build::GraphTask> {
        let Some(p) = &self.persistent else {
            return Vec::new();
        };
        if self.deleted || self.load_state != LoadState::Loaded {
            return Vec::new();
        }
        let seen = self.graph_epoch.load(std::sync::atomic::Ordering::SeqCst);
        let mut tasks = Vec::new();
        for spec in self
            .indexes
            .iter()
            .filter(|s| crate::index::uses_hnsw_graph(&s.index_type))
        {
            let Some(field_pos) =
                self.schema.fields.iter().position(|f| {
                    f.name == spec.field_name && f.data_type == DataType::FloatVector
                })
            else {
                continue;
            };
            let Some(metric) = Metric::parse(&spec.metric_type.to_uppercase()) else {
                continue;
            };
            let Some(params) = crate::hnsw::Params::from_spec(&spec.params) else {
                continue;
            };
            for ((partition, file), source) in &p.data_sources {
                let mut parts: Vec<&Chunk> = self
                    .chunks
                    .values()
                    .filter(|c| c.source == *source && c.generation == 0)
                    .collect();
                parts.sort_by_key(|c| c.row_start);
                let mut next = 0;
                for chunk in &parts {
                    if chunk.row_start != next {
                        next = usize::MAX;
                        break;
                    }
                    next += chunk.data.seqs.len();
                }
                let Some(first) = parts.first() else {
                    continue;
                };
                if next == usize::MAX
                    || next < crate::graph_build::MIN_GRAPH_ROWS
                    || first.data.graphs.get(field_pos).is_some()
                {
                    continue;
                }
                let ColumnData::FloatVector { dim, .. } = first.data.columns[field_pos].values()
                else {
                    continue;
                };
                let norm_stride = self.schema.vector_count();
                let norm_offset = self.schema.vector_ordinal(field_pos);
                let partition_dir = p.dir.join("partitions").join(partition);
                tasks.push(crate::graph_build::GraphTask {
                    collection: handle.clone(),
                    chunks: parts
                        .iter()
                        .map(|c| (c.row_start, Arc::downgrade(&c.data)))
                        .collect(),
                    epoch: Arc::clone(&self.graph_epoch),
                    seen,
                    field_pos,
                    field_name: spec.field_name.clone(),
                    metric,
                    dim: *dim,
                    norm_stride,
                    norm_offset,
                    params,
                    indexes_dir: partition_dir.join("indexes"),
                    segment_path: partition_dir.join(file),
                    attempts: 0,
                    not_before: None,
                });
            }
        }
        tasks
    }

    /// 发布前的复核（0041 第 3 步设计第 4 条）：collection 未删除、仍是 loaded、代号未变，且块仍在当前块表中。
    pub(crate) fn graph_publishable(&self, chunks: &[(usize, Arc<ChunkData>)], seen: u64) -> bool {
        !self.deleted
            && self.load_state == LoadState::Loaded
            && self.graph_epoch.load(std::sync::atomic::Ordering::SeqCst) == seen
            && chunks.iter().all(|(start, data)| {
                self.chunks.values().any(|c| {
                    c.generation == 0 && c.row_start == *start && Arc::ptr_eq(&c.data, data)
                })
            })
    }

    /// 测试用：把已挂的图都换成入口不可达的图，检验图找不足结果时的回退。
    #[cfg(test)]
    pub(crate) fn make_graphs_unreachable(&self) {
        for chunk in self.chunks.values() {
            for slot in chunk.data.graphs.0.lock().iter_mut() {
                slot.1 = Arc::new(slot.1.unreachable());
            }
        }
    }

    /// 已建图的（段数据文件名, 字段）数，供测试观察后台构建。
    #[cfg(test)]
    pub(crate) fn graph_count(&self) -> usize {
        self.chunks
            .values()
            .map(|c| c.data.graphs.0.lock().len())
            .sum()
    }

    /// 按物理行数：被删除隐藏的行仍在 segment 中，3.x 照样为它建索引。
    fn has_committed_rows(&self) -> Result<bool> {
        let Some(p) = &self.persistent else {
            return Ok(false);
        };
        for source in p.data_sources.values() {
            let rows = p
                .visibility
                .source_len(*source)
                .ok_or_else(|| EngineError::Storage("manifest read source missing".into()))?;
            if rows > 0 {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn has_committed_rows_without_sidecar(&self, spec: &IndexSpec) -> Result<bool> {
        let Some(p) = &self.persistent else {
            return Ok(false);
        };
        for ((partition, file), source) in &p.data_sources {
            let dir = p.dir.join("partitions").join(partition).join("indexes");
            let rows = p
                .visibility
                .source_len(*source)
                .ok_or_else(|| EngineError::Storage("manifest read source missing".into()))?;
            if rows == 0 {
                continue;
            }
            let stem = std::path::Path::new(file)
                .file_stem()
                .and_then(|s| s.to_str())
                .ok_or_else(|| {
                    EngineError::Storage("manifest data filename has no source stem".into())
                })?;
            let path = dir.join(format!(
                "{stem}.{}.{}.idx",
                spec.field_name,
                spec.index_type.to_lowercase()
            ));
            // os.path.exists 跟随链接；只看存在性，不读取或校验 3.x 的索引内容。
            match std::fs::metadata(&path) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
                Err(e) => {
                    return Err(EngineError::Storage(format!(
                        "index sidecar metadata at {path:?}: {e}"
                    )));
                }
            }
        }
        Ok(false)
    }

    /// 3.x：没有任何索引定义时 release 不生效，collection 仍可检索。
    pub fn release(&mut self) {
        // 3.x `release()` 不论有没有索引定义都清空各 segment 的稀疏缓存。
        self.invalidate_sparse();
        if !self.indexes.is_empty() {
            self.load_state = LoadState::Released;
        }
    }

    pub fn indexes(&self) -> &[IndexSpec] {
        &self.indexes
    }

    pub fn index(&self, field_name: &str) -> Option<&IndexSpec> {
        self.indexes.iter().find(|s| s.field_name == field_name)
    }

    /// 3.x DescribeIndex：collection 没有任何索引时先报错；指定字段时只返回该字段的索引。
    /// 文案中的集合名取请求中的名字（3.x 用 `request.collection_name`，经别名访问时是别名）。
    pub fn describe_indexes(
        &self,
        field_name: Option<&str>,
        requested_name: &str,
    ) -> Result<Vec<&IndexSpec>> {
        if self.indexes.is_empty() {
            return Err(EngineError::IndexNotFound(format!(
                "no index on collection {}",
                py_repr(requested_name)
            )));
        }
        match field_name {
            None => Ok(self.indexes.iter().collect()),
            Some(f) => self.index(f).map(|spec| vec![spec]).ok_or_else(|| {
                EngineError::IndexNotFound(format!(
                    "no index on field {} of collection {}",
                    py_repr(f),
                    py_repr(requested_name)
                ))
            }),
        }
    }

    /// 保存索引定义，不改变 load 状态（3.x 的 Milvus 语义）。
    pub fn create_index(&mut self, field_name: &str, req: IndexRequest) -> Result<()> {
        if self.deleted {
            return Err(EngineError::CollectionNotFound(self.name.clone()));
        }
        if self.persistent.is_some() {
            return Err(EngineError::Storage(
                "persisted index changes must enter through Db".to_owned(),
            ));
        }
        self.create_index_inner(field_name, req)
    }

    fn create_index_inner(&mut self, field_name: &str, req: IndexRequest) -> Result<()> {
        let spec = self.prepare_create_index(field_name, req)?;
        self.indexes.push(spec);
        self.invalidate_sparse();
        Ok(())
    }

    /// 3.x 在 release、create_index 与 drop_index 时丢弃已建的稀疏倒排：先递增代号再清空，见
    /// [`SparseCache::publish`]。
    fn invalidate_sparse(&self) {
        self.sparse_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        for chunk in self.chunks.values() {
            chunk.data.sparse.clear();
        }
        self.invalidate_graphs();
    }

    /// HNSW 图与稀疏倒排在同样的时机作废（release、create_index、drop_index），另外 load 时也递增代号：
    /// release 之前排队、load 之后才完成的构建属于上一轮，丢弃后按新一轮重新排队。
    fn invalidate_graphs(&self) {
        self.graph_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        for chunk in self.chunks.values() {
            chunk.data.graphs.clear();
        }
    }

    pub(crate) fn prepare_create_index(
        &self,
        field_name: &str,
        req: IndexRequest,
    ) -> Result<IndexSpec> {
        if self.deleted {
            return Err(EngineError::CollectionNotFound(self.name.clone()));
        }
        if self.index(field_name).is_some() {
            return Err(EngineError::IndexAlreadyExists(field_name.to_owned()));
        }
        let field = self.schema.field(field_name).ok_or_else(|| {
            EngineError::schema(format!(
                "unknown field {} for create_index",
                py_repr(field_name)
            ))
        })?;
        build_spec(field, req)
    }

    pub(crate) fn prepare_drop_index(
        &self,
        field_name: &str,
        index_name: &str,
    ) -> Result<Vec<IndexSpec>> {
        if self.deleted {
            return Err(EngineError::CollectionNotFound(self.name.clone()));
        }
        if self.indexes.is_empty() {
            return Err(EngineError::IndexNotFound("no index to drop".to_owned()));
        }
        let field = if !field_name.is_empty() {
            Some(field_name)
        } else {
            self.indexes
                .iter()
                .find(|spec| format!("{}_idx", spec.field_name) == index_name)
                .map(|spec| spec.field_name.as_str())
        };
        if let Some(field) = field
            && self.index(field).is_none()
        {
            return Err(self.drop_field_error(field));
        }
        if self.load_state == LoadState::Loaded {
            return Err(EngineError::schema(
                "index cannot be dropped on loaded collection; call release() first",
            ));
        }
        Ok(self
            .indexes
            .iter()
            .filter(|spec| field.is_none_or(|f| f == spec.field_name))
            .cloned()
            .collect())
    }

    fn drop_field_error(&self, field: &str) -> EngineError {
        EngineError::IndexNotFound(format!(
            "no index on field {}; indexed fields: [{}]",
            py_repr(field),
            self.indexes
                .iter()
                .map(|s| py_repr(&s.field_name))
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }

    pub(crate) fn validate_index_change(&self, change: &crate::index::IndexChange) -> Result<()> {
        if self.deleted {
            return Err(EngineError::CollectionNotFound(self.name.clone()));
        }
        match change {
            crate::index::IndexChange::Create(spec) => {
                if self.index(&spec.field_name).is_some() {
                    return Err(EngineError::IndexAlreadyExists(spec.field_name.clone()));
                }
            }
            crate::index::IndexChange::Drop(specs) => {
                if self.indexes.is_empty() {
                    return Err(EngineError::IndexNotFound("no index to drop".to_owned()));
                }
                for spec in specs {
                    if self.index(&spec.field_name).is_none() {
                        return Err(self.drop_field_error(&spec.field_name));
                    }
                }
                if self.load_state == LoadState::Loaded {
                    return Err(EngineError::schema(
                        "index cannot be dropped on loaded collection; call release() first",
                    ));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn publish_index_change(&mut self, change: crate::index::IndexChange) {
        self.invalidate_sparse();
        match change {
            crate::index::IndexChange::Create(spec) => self.indexes.push(spec),
            crate::index::IndexChange::Drop(specs) => {
                self.indexes
                    .retain(|old| !specs.iter().any(|spec| spec.field_name == old.field_name));
                if self.indexes.is_empty() {
                    self.load_state = LoadState::Loaded;
                }
            }
        }
    }

    /// 写入一批数据，逐行返回主键（批内重复的主键原样重复）。
    ///
    /// 校验全部通过才写入；校验顺序与错误信息与 3.x 的 `validate_record` 一致，
    /// 畸形的 JSON 与动态字段按 0004「决策」明确报错。
    pub fn insert(&mut self, batch: InsertBatch) -> Result<Vec<Pk>> {
        if self.deleted {
            return Err(EngineError::CollectionNotFound(self.name.clone()));
        }
        if self.persistent.is_some() {
            return Err(EngineError::Storage(
                "persisted writes must enter through Db".to_owned(),
            ));
        }
        self.insert_inner(batch)
    }

    pub(crate) fn insert_from_db(&mut self, batch: InsertBatch) -> Result<Vec<Pk>> {
        self.insert_inner(batch)
    }

    pub(crate) fn insert_partition_from_db(
        &mut self,
        batch: InsertBatch,
        partition: &str,
    ) -> Result<Vec<Pk>> {
        self.insert_partition_inner(batch, partition)
    }

    pub(crate) fn upsert_partition_from_db(
        &mut self,
        mut batch: InsertBatch,
        partition: &str,
    ) -> Result<Vec<Pk>> {
        if self.schema.partition_key().is_some() {
            return self.insert_key_batch(batch, true);
        }
        if self.deleted {
            return Err(EngineError::CollectionNotFound(self.name.clone()));
        }
        let n = batch.num_rows;
        if n == 0 {
            return Ok(Vec::new());
        }
        for (name, values) in &batch.columns {
            check_column_len(name, values, n)?;
        }
        self.check_function_outputs(&batch)?;
        self.generate_function_outputs(&mut batch, true);
        let dynamic = self.decode_dynamic(&batch);
        let mut supplied: HashMap<&str, &InputValues> = HashMap::new();
        let mut json_checks: HashMap<&str, Vec<&InputValues>> = HashMap::new();
        for (name, values) in &batch.columns {
            if name != META_FIELD
                && self.schema.field(name).is_some()
                && let Some(previous) = supplied.insert(name, values)
            {
                json_checks.entry(name.as_str()).or_default().push(previous);
            }
        }
        retain_masked_json(&supplied, &mut json_checks);
        let pk_field = &self.schema.fields[self.pk_pos];
        self.decode_inherited_sparse(&supplied, n)?;
        let mut fields: Vec<ColumnData> =
            self.schema.fields.iter().map(ColumnData::empty).collect();
        let mut array_inputs: HashMap<usize, Vec<Option<InputValues>>> = HashMap::new();
        let mut other_vectors: HashMap<usize, Vec<Option<InputValues>>> = HashMap::new();
        let mut metas = Vec::with_capacity(n);
        for row in 0..n {
            let candidate = supplied
                .get(pk_field.name.as_str())
                .and_then(|values| input_pk(values, row));
            let current = candidate.as_ref().and_then(|pk| self.pk_index.get(pk));
            let mut values = if let Some(old) = current {
                // 提供了的字段随后被覆盖，不解码旧值：3.x 只解码继承下来的稀疏值。
                self.chunks[&old.chunk]
                    .columns
                    .iter()
                    .zip(&self.schema.fields)
                    .map(|(column, field)| {
                        if supplied.contains_key(field.name.as_str()) {
                            Ok(InputValues::Null(1))
                        } else {
                            input_from_column(column, old.row)
                        }
                    })
                    .collect::<Result<Vec<_>>>()?
            } else {
                Vec::new()
            };
            if values.is_empty() {
                values = self
                    .schema
                    .fields
                    .iter()
                    .map(|_| InputValues::Int(Vec::new()))
                    .collect();
            }
            let mut present = vec![current.is_some(); values.len()];
            for (i, field) in self.schema.fields.iter().enumerate() {
                if let Some(input) = supplied.get(field.name.as_str()) {
                    values[i] = input_row(input, row);
                    present[i] = true;
                }
            }
            if pk_field.auto_id && (!present[self.pk_pos] || input_is_null(&values[self.pk_pos], 0))
            {
                let seq = self
                    .next_seq
                    .checked_add(row as u64)
                    .ok_or_else(|| EngineError::invalid("auto_id space exhausted"))?;
                values[self.pk_pos] = InputValues::Int(vec![
                    i64::try_from(seq)
                        .map_err(|_| EngineError::invalid("auto_id space exhausted"))?,
                ]);
                present[self.pk_pos] = true;
            }
            let mut meta = if let Some(old) = current {
                self.chunks[&old.chunk]
                    .meta
                    .as_ref()
                    .map_or_else(Map::new, |m| m[old.row].clone())
            } else {
                Map::new()
            };
            meta.extend(dynamic.maps[row].clone());
            let row_fields: HashMap<&str, &InputValues> = self
                .schema
                .fields
                .iter()
                .enumerate()
                .filter(|(i, _)| present[*i])
                .map(|(i, field)| (field.name.as_str(), &values[i]))
                .collect();
            let row_dynamic = Dynamic {
                maps: vec![meta.clone()],
                errors: vec![dynamic.errors[row].clone()],
            };
            self.validate_row(&row_fields, &row_dynamic, 0, &json_checks, row)?;
            for (i, field) in self.schema.fields.iter().enumerate() {
                if field.data_type == DataType::Array {
                    let (input, index) =
                        resolved_input(field, present[i].then_some(&values[i]), 0)?
                            .ok_or_else(|| EngineError::schema("validated ARRAY lost field"))?;
                    let list = crate::data::array::row_input(&input, index)?
                        .map(std::borrow::Cow::into_owned);
                    array_inputs.entry(i).or_default().push(list);
                    continue;
                }
                // 和 ARRAY 一样要等全部行校验完：这里转换会抢先报错，维度不符时还无法拼进列。
                if Some(i) != self.vector_pos && field.data_type == DataType::FloatVector {
                    other_vectors
                        .entry(i)
                        .or_default()
                        .push(present[i].then(|| values[i].clone()));
                    continue;
                }
                let converted = convert_optional(field, present[i].then_some(&values[i]), 1)?;
                fields[i].push_row(&converted, 0);
            }
            metas.push(meta);
        }
        // 与参照一样，全部行的业务检查完成后才做 ARRAY 元素的 Arrow 转换。
        self.resolve_write_partition(partition)?;
        self.check_other_vectors(n, |row, field| {
            other_vectors.get(&field)?[row].as_ref().map(|v| (v, 0))
        })?;
        for (i, rows) in other_vectors {
            for input in &rows {
                let converted = convert_optional(&self.schema.fields[i], input.as_ref(), 1)?;
                fields[i].push_row(&converted, 0);
            }
        }
        for (i, rows) in array_inputs {
            fields[i] =
                convert_optional(&self.schema.fields[i], Some(&InputValues::Array(rows)), n)?;
        }
        let mut columns: Vec<(String, InputValues)> = self
            .schema
            .fields
            .iter()
            .zip(fields.iter())
            .map(|(field, column)| Ok((field.name.clone(), input_from_column_all(column)?)))
            .collect::<Result<_>>()?;
        if self.schema.enable_dynamic_field {
            columns.push((
                META_FIELD.to_owned(),
                InputValues::Json(
                    metas
                        .iter()
                        .map(serde_json::to_vec)
                        .collect::<std::result::Result<_, _>>()
                        .map_err(|error| EngineError::schema(error.to_string()))?,
                ),
            ));
        }
        self.insert_columns(
            InsertBatch {
                num_rows: n,
                columns,
            },
            partition,
            false,
        )
    }

    pub(crate) fn delete_from_db(&mut self, pks: &[Pk]) -> Result<usize> {
        self.delete_partition_from_db(pks, "")
    }

    pub(crate) fn delete_partition_from_db(
        &mut self,
        pks: &[Pk],
        partition: &str,
    ) -> Result<usize> {
        if self.deleted {
            return Err(EngineError::CollectionNotFound(self.name.clone()));
        }
        if pks.is_empty() {
            return Ok(0);
        }
        let target = self.resolve_delete_partition(partition)?;
        let seq = self.next_seq;
        self.next_seq = seq
            .checked_add(1)
            .ok_or_else(|| EngineError::invalid("_seq space exhausted"))?;
        self.delete_at_seq(pks, seq, target)
    }

    pub(crate) fn delete_partition_literals_from_db(
        &mut self,
        literals: &[PkLiteral],
        partition: &str,
    ) -> Result<Vec<Pk>> {
        if self.deleted {
            return Err(EngineError::CollectionNotFound(self.name.clone()));
        }
        if literals.is_empty() {
            return Ok(Vec::new());
        }
        let target = self.resolve_delete_partition(partition)?;
        if let Some(target) = target {
            // 删除记录按主键全局生效，所以指定分区时只能删除该分区里可见的主键，否则会删掉其他分区的行（0055）。
            let pks = self.literal_pks_in_partition(literals, target);
            self.delete_partition_from_db(&pks, partition)?;
            return Ok(pks);
        }
        let seq = self.next_seq;
        self.next_seq = seq
            .checked_add(1)
            .ok_or_else(|| EngineError::invalid("_seq space exhausted"))?;
        let varchar = self.schema.fields[self.pk_pos].data_type == DataType::VarChar;
        let pks = literals
            .iter()
            .map(|literal| match (varchar, literal) {
                (false, PkLiteral::Int(value)) => Ok(Pk::Int64(*value)),
                (true, PkLiteral::Str(value)) => Ok(Pk::VarChar(value.clone())),
                (_, PkLiteral::IntOutOfRange) => Err(EngineError::invalid(
                    "Python int too large to convert to C long",
                )),
                (false, PkLiteral::Str(value)) => Err(EngineError::invalid(format!(
                    "Could not convert {} with type str: tried to convert to int64",
                    py_repr(value)
                ))),
                (true, PkLiteral::Int(_)) => {
                    Err(EngineError::invalid("Expected bytes, got a 'int' object"))
                }
            })
            .collect::<Result<Vec<_>>>()?;
        self.delete_at_seq(&pks, seq, target)?;
        Ok(pks)
    }

    fn delete_at_seq(&mut self, pks: &[Pk], seq: u64, target: Option<u32>) -> Result<usize> {
        if let Some(persistent) = self.persistent.as_mut() {
            persistent
                .append_partition_delete(&self.schema, pks, seq, target)
                .map_err(EngineError::Storage)?;
        }
        if let Some(memory) = self.memory_key.as_mut() {
            for pk in pks {
                memory
                    .visibility
                    .apply_local_delete(SourceId(1), pk.clone(), seq)
                    .map_err(|e| EngineError::Storage(e.to_string()))?;
            }
        }
        for pk in pks {
            if let Some(old) = self.pk_index.remove(pk) {
                self.clear_live(old);
            }
        }
        Ok(pks.len())
    }

    fn insert_inner(&mut self, batch: InsertBatch) -> Result<Vec<Pk>> {
        self.insert_partition_inner(batch, "_default")
    }

    /// 指定分区中可见的主键，去重并保持请求次序；类型不符的字面量查不到，与按主键读取相同。
    fn literal_pks_in_partition(&self, literals: &[PkLiteral], partition: u32) -> Vec<Pk> {
        let mut seen = HashSet::new();
        self.literal_pks(literals)
            .filter(|pk| match self.partition_visibility() {
                Some(visibility) => visibility.visible_data(pk, Some(&[partition])).is_some(),
                None => partition == 0 && self.pk_index.get(pk).is_some(),
            })
            .filter(|pk| seen.insert(pk.clone()))
            .collect()
    }

    /// 没有指定分区时为 `None`。
    pub(crate) fn resolve_delete_partition(&self, name: &str) -> Result<Option<u32>> {
        if name.is_empty() {
            Ok(None)
        } else {
            self.resolve_write_partition(name).map(Some)
        }
    }

    fn resolve_write_partition(&self, name: &str) -> Result<u32> {
        let name = if name.is_empty() { "_default" } else { name };
        if let Some(p) = &self.persistent {
            if !p.manifest.partitions.contains_key(name) {
                return Err(EngineError::PartitionNotFound(name.to_owned()));
            }
            return p
                .partitions
                .id(name)
                .ok_or_else(|| EngineError::Storage("partition identifier missing".into()));
        }
        if let Some(memory) = &self.memory_key {
            return memory
                .registry
                .id(name)
                .ok_or_else(|| EngineError::PartitionNotFound(name.into()));
        }
        if name == "_default" {
            Ok(0)
        } else {
            Err(EngineError::PartitionNotFound(name.to_owned()))
        }
    }

    fn insert_partition_inner(&mut self, batch: InsertBatch, partition: &str) -> Result<Vec<Pk>> {
        self.insert_columns(batch, partition, true)
    }

    /// `request` 为假时批次是 upsert 合并后的整行：函数输出已按请求生成，不再检查或重新生成。
    fn insert_columns(
        &mut self,
        mut batch: InsertBatch,
        partition: &str,
        request: bool,
    ) -> Result<Vec<Pk>> {
        if self.schema.partition_key().is_some() {
            return self.insert_key_batch(batch, false);
        }
        if self.deleted {
            return Err(EngineError::CollectionNotFound(self.name.clone()));
        }
        let n = batch.num_rows;
        // 3.x：num_rows 为 0 时不看列内容，直接返回空结果。
        if n == 0 {
            return Ok(Vec::new());
        }
        for (name, values) in &batch.columns {
            check_column_len(name, values, n)?;
        }
        if request {
            self.check_function_outputs(&batch)?;
        }

        // 与 validate_row 对第 0 行最先做的两项检查相同。提前做，避免在缺列时仍按 num_rows
        // 为动态字段分配内存（num_rows 由请求给出，没有列时不受列长度检查的约束）。nullable 向量缺列时按全为空
        // 写入，这时 num_rows × dim 由 gRPC 解码封顶在一个请求能携带的浮点数以内（0038）。
        let has_column = |name: &str| batch.columns.iter().any(|(n, _)| n == name);
        let pk = &self.schema.fields[self.pk_pos];
        if !pk.auto_id && pk.default_value.is_none() && !has_column(&pk.name) {
            return Err(EngineError::schema(format!(
                "primary key {} missing or None",
                py_repr(&pk.name)
            )));
        }
        if let Some(vector) = self.vector_pos.map(|pos| &self.schema.fields[pos])
            && !vector.nullable
            && !has_column(&vector.name)
        {
            return Err(EngineError::schema(format!(
                "vector field {} missing or None",
                py_repr(&vector.name)
            )));
        }
        if request {
            self.generate_function_outputs(&mut batch, false);
        }

        let dynamic = self.decode_dynamic(&batch);
        // 同名列以后出现者为准（3.x 逐列写入同一个 dict）。
        let mut by_name: HashMap<&str, &InputValues> = HashMap::new();
        let mut json_checks: HashMap<&str, Vec<&InputValues>> = HashMap::new();
        for (name, values) in &batch.columns {
            if name != META_FIELD
                && self.schema.field(name).is_some()
                && let Some(previous) = by_name.insert(name.as_str(), values)
            {
                json_checks.entry(name.as_str()).or_default().push(previous);
            }
        }
        retain_masked_json(&by_name, &mut json_checks);
        for row in 0..n {
            self.validate_row(&by_name, &dynamic, row, &json_checks, row)?;
        }
        let partition = self.resolve_write_partition(partition)?;
        self.check_other_vectors(n, |row, field| {
            by_name
                .get(self.schema.fields[field].name.as_str())
                .map(|values| (*values, row))
        })?;

        let pk_field = &self.schema.fields[self.pk_pos];
        let auto_pk = pk_field.auto_id && !by_name.contains_key(pk_field.name.as_str());
        let first_seq = self.next_seq;
        let next_seq = first_seq
            .checked_add(n as u64)
            .ok_or_else(|| EngineError::invalid("_seq space exhausted"))?;
        let seqs: Vec<u64> = (first_seq..next_seq).collect();
        let mut columns = Vec::with_capacity(self.schema.fields.len());
        for (i, field) in self.schema.fields.iter().enumerate() {
            let null_auto_pk = if i == self.pk_pos && pk_field.auto_id && !auto_pk {
                let mut found = false;
                if let Some(input) = by_name.get(pk_field.name.as_str()) {
                    for row in 0..n {
                        found |= input_is_null(input, row);
                    }
                }
                found
            } else {
                false
            };
            let column = if i == self.pk_pos && (auto_pk || null_auto_pk) {
                ColumnData::Int64(
                    seqs.iter()
                        .enumerate()
                        .map(|(row, s)| {
                            if let Some(input) = by_name.get(pk_field.name.as_str())
                                && !input.is_null(row)
                                && let Some(Pk::Int64(id)) = input_pk(input, row)
                            {
                                return Ok(id);
                            }
                            i64::try_from(*s)
                        })
                        .collect::<Result<_, _>>()
                        .map_err(|_| EngineError::invalid("auto_id space exhausted"))?,
                )
            } else {
                convert_optional(field, by_name.get(field.name.as_str()).copied(), n)?
            };
            columns.push(column);
        }
        let meta = self.schema.enable_dynamic_field.then_some(dynamic.maps);
        let (source, row_start) = self.persistent.as_ref().map_or_else(
            || {
                (
                    SourceId(1),
                    self.chunks
                        .last_key_value()
                        .map_or(0, |(_, chunk)| chunk.row_start + chunk.live.len),
                )
            },
            |p| (p.active.source, p.active.physical_rows()),
        );
        if self.persistent.is_some() {
            let normalized = crate::storage::arrow_data::normalize_data_json(&self.schema, columns)
                .map_err(|error| match error {
                    crate::storage::arrow_data::ArrowDataError::NonFiniteJsonNumber { .. } => {
                        EngineError::InvalidArgument(error.to_string())
                    }
                    _ => EngineError::Storage(error.to_string()),
                })?;
            let norms = flat::row_norms(normalized.columns()).into();
            let has_null_vector = has_null_dense_vector(&self.schema, normalized.columns());
            // 在 WAL 追加之前消费序号：部分写盘失败时进程内后续写入不得复用同一 _seq。
            self.next_seq = next_seq;
            let applied = self
                .persistent
                .as_mut()
                .ok_or_else(|| EngineError::Storage("persistent state missing".into()))?
                .append_normalized_partition(seqs, normalized, meta, partition)
                .map_err(EngineError::Storage)?;
            Ok(self.publish_insert_shared(applied, norms, source, row_start, n, has_null_vector))
        } else {
            let norms = flat::row_norms(&columns).into();
            self.next_seq = next_seq;
            Ok(self.publish_insert(columns, meta, norms, seqs, source, row_start))
        }
    }

    /// 规则 8 不允许静默：空向量写成 Arrow null，pyarrow 低于 26 的 3.x 打不开这个集合（0038）。
    fn emit_null_vector_warning(&mut self) {
        if self.null_vector_warned || self.persistent.is_none() {
            return;
        }
        self.null_vector_warned = true;
        // 调用方在 WAL 追加之后、不可失败的区段里：eprintln! 在 stderr 不可写（如读端已退出的管道）时会
        // panic 并毒化集合，而这只是提示，写不出去不影响写入。
        let _ = writeln!(
            std::io::stderr(),
            "collection {} now stores null vectors; milvus-lite 3.x can open it only with pyarrow 26 or later",
            py_repr(&self.name)
        );
    }

    fn publish_insert(
        &mut self,
        columns: Vec<ColumnData>,
        meta: Option<Vec<Map<String, Value>>>,
        norms: FloatBuf,
        seqs: Vec<u64>,
        source: SourceId,
        row_start: usize,
    ) -> Vec<Pk> {
        let has_null_vector = has_null_dense_vector(&self.schema, &columns);
        if has_null_vector {
            self.emit_null_vector_warning();
        }
        let generation = self.persistent.as_ref().map_or(1, |p| p.generation);
        let decoded = Arc::new(DecodedData {
            seqs,
            columns,
            meta,
        });
        self.publish_insert_decoded(decoded, norms, source, row_start, generation, true)
    }

    /// 持久化写入复用 `MemTable` 尾合并产出的不可变 `Arc<DecodedData>`，消除活跃代双份驻留与重复尾合并（0051）。
    fn publish_insert_shared(
        &mut self,
        applied: crate::storage::memtable::AppliedBatch,
        norms: FloatBuf,
        source: SourceId,
        row_start: usize,
        n: usize,
        has_null_vector: bool,
    ) -> Vec<Pk> {
        // WAL 已成功追加；后续内存更新必须保持不可失败。
        if has_null_vector {
            self.emit_null_vector_warning();
        }
        let generation = self.persistent.as_ref().map_or(1, |p| p.generation);
        let crate::storage::memtable::AppliedBatch { batch, merged_tail } = applied;
        if merged_tail == 0 && batch.seqs.len() == n {
            return self.publish_insert_decoded(batch, norms, source, row_start, generation, false);
        }
        if merged_tail > 0 && batch.seqs.len() >= n {
            let base = batch.seqs.len() - n;
            // 并发 flush 或后台 compaction 可能在全局末尾追加已提交块，故按 source 过滤取本源尾块。
            let mut tail_ids: Vec<usize> = self
                .chunks
                .iter()
                .rev()
                .filter(|(_, chunk)| chunk.source == source)
                .take(merged_tail)
                .map(|(&id, _)| id)
                .collect();
            tail_ids.reverse();
            let aligned = tail_ids.len() == merged_tail && {
                let first_start = self.chunks[&tail_ids[0]].row_start;
                let mut cursor = first_start;
                let mut ok = true;
                for &id in &tail_ids {
                    let chunk = &self.chunks[&id];
                    if chunk.generation != generation || chunk.row_start != cursor {
                        ok = false;
                        break;
                    }
                    cursor += chunk.live.len;
                }
                ok && cursor == row_start && (cursor - first_start) == base
            };
            if aligned {
                let left_id = tail_ids[0];
                let mut new_orders = Vec::with_capacity(n);
                let mut new_live = vec![true; n];
                let mut ids = Vec::with_capacity(n);
                for local in 0..n {
                    let merged_row = base + local;
                    let pk = pk_at(&batch.columns[self.pk_pos], merged_row);
                    let previous = self.pk_index.get(&pk).copied();
                    let order = match previous {
                        Some(old) if old.chunk == left_id && old.row >= base => old.order,
                        Some(old) if self.chunks[&old.chunk].generation == generation => old.order,
                        _ => {
                            let order = self.next_order;
                            self.next_order += 1;
                            order
                        }
                    };
                    new_orders.push(order);
                    let new_ref = RowRef {
                        order,
                        chunk: left_id,
                        row: merged_row,
                    };
                    // _seq 严格递增，因此新行总是该主键的最新版本（不变量 1–2）。
                    if let Some(old) = self.pk_index.insert(pk.clone(), new_ref) {
                        if old.chunk == left_id && old.row >= base {
                            new_live[old.row - base] = false;
                        } else {
                            self.clear_live(old);
                        }
                    }
                    ids.push(pk);
                }
                let total = batch.seqs.len();
                let vectors = self.schema.vector_count();
                let mut merged_norms = Vec::with_capacity(total.saturating_mul(vectors));
                let mut merged_orders = Vec::with_capacity(total);
                let mut merged_live = Vec::with_capacity(total);
                let mut row_offset = 0_usize;
                for &id in &tail_ids {
                    let chunk = &self.chunks[&id];
                    let len = chunk.live.len;
                    merged_norms.extend_from_slice(&chunk.norms);
                    merged_orders.extend_from_slice(&chunk.orders);
                    for row in 0..len {
                        let alive = chunk.live.get(row);
                        merged_live.push(alive);
                        if id != left_id && alive {
                            let pk = pk_at(&chunk.columns[self.pk_pos], row);
                            if let Some(at) = self.pk_index.get_mut(&pk)
                                && at.chunk == id
                                && at.row == row
                            {
                                at.chunk = left_id;
                                at.row = row_offset + row;
                            }
                        }
                    }
                    row_offset += len;
                }
                merged_norms.extend_from_slice(&norms);
                merged_orders.extend_from_slice(&new_orders);
                merged_live.extend_from_slice(&new_live);
                let first_start = self.chunks[&left_id].row_start;
                let ncols = batch.columns.len();
                let merged_chunk = Chunk {
                    data: Arc::new(ChunkData {
                        decoded: batch,
                        norms: merged_norms.into(),
                        orders: merged_orders,
                        sparse: SparseCache::default(),
                        graphs: GraphCache::default(),
                        json_safe: JsonSafeCache::new(ncols),
                    }),
                    live: SourceBits::from_live(&merged_live),
                    global_live: None,
                    generation,
                    source,
                    row_start: first_start,
                    source_rank: 0,
                };
                for &id in &tail_ids[1..] {
                    self.chunks.remove(&id);
                }
                self.chunks.insert(left_id, merged_chunk);
                return ids;
            }
        }
        // 防御性回退（仅当异常或测试人为破坏块对齐）：仅从 batch 末尾切片本次新来的 n 行常规发布。
        let base = batch.seqs.len().saturating_sub(n);
        let tail = slice_decoded_tail(&self.schema, &batch, base);
        self.publish_insert_decoded(Arc::new(tail), norms, source, row_start, generation, true)
    }

    fn publish_insert_decoded(
        &mut self,
        decoded: Arc<DecodedData>,
        norms: FloatBuf,
        source: SourceId,
        row_start: usize,
        generation: u64,
        merge: bool,
    ) -> Vec<Pk> {
        let n = decoded.seqs.len();
        let chunk_idx = self.next_chunk;
        self.next_chunk += 1;
        let ncols = decoded.columns.len();
        let mut chunk = Chunk {
            data: Arc::new(ChunkData {
                decoded,
                norms,
                orders: Vec::with_capacity(n),
                sparse: SparseCache::default(),
                graphs: GraphCache::default(),
                json_safe: JsonSafeCache::new(ncols),
            }),
            live: SourceBits::all_ones(n),
            global_live: None,
            generation,
            source,
            row_start,
            source_rank: 0,
        };
        let mut ids = Vec::with_capacity(n);
        for row in 0..n {
            let pk = pk_at(&chunk.columns[self.pk_pos], row);
            let previous = self.pk_index.get(&pk).copied();
            let order = match previous {
                Some(old) if old.chunk == chunk_idx => old.order,
                Some(old) if self.chunks[&old.chunk].generation == generation => old.order,
                _ => {
                    let order = self.next_order;
                    self.next_order += 1;
                    order
                }
            };
            // 尚未发布的局部块独占此 Arc，不会复制列数据；发布后不得补写位次。
            Arc::make_mut(&mut chunk.data).orders.push(order);
            let new_ref = RowRef {
                order,
                chunk: chunk_idx,
                row,
            };
            // _seq 严格递增，因此新行总是该主键的最新版本（不变量 1–2）。
            if let Some(old) = self.pk_index.insert(pk.clone(), new_ref) {
                if old.chunk == chunk_idx {
                    chunk.live.set(old.row, false);
                } else {
                    self.clear_live(old);
                }
            }
            ids.push(pk);
        }
        self.chunks.insert(chunk_idx, chunk);
        if merge {
            self.merge_tail();
        }
        ids
    }

    /// 只钉住命中的数据块，主键索引留在状态锁内，避免按总行数复制索引。
    pub fn prepare_get(&self, pks: &[Pk], output_fields: &[String]) -> Result<GetSnapshot> {
        self.prepare_partition_get(pks, output_fields, &[])
    }

    pub fn prepare_partition_get(
        &self,
        pks: &[Pk],
        output_fields: &[String],
        names: &[String],
    ) -> Result<GetSnapshot> {
        self.require_loaded()?;
        let selected = self.resolve_partitions(names)?;
        let mut snapshot = self.read_metadata();
        let mut mapping = HashMap::new();
        let mut locations = HashMap::<_, std::collections::BTreeMap<usize, (usize, &Chunk)>>::new();
        if selected.is_some() {
            for (&id, chunk) in &self.chunks {
                locations
                    .entry(chunk.source)
                    .or_default()
                    .insert(chunk.row_start, (id, chunk));
            }
        }
        let refs = pks
            .iter()
            .filter_map(|pk| {
                let mut at = if let Some(selected) = &selected {
                    if let Some(visibility) = self.partition_visibility() {
                        let at = visibility.visible_data(pk, Some(selected))?;
                        let (id, chunk) =
                            locations.get(&at.source)?.range(..=at.row).next_back()?.1;
                        if at.row - chunk.row_start >= chunk.seqs.len() {
                            return None;
                        }
                        RowRef {
                            chunk: *id,
                            row: at.row - chunk.row_start,
                            order: chunk.orders[at.row - chunk.row_start],
                        }
                    } else {
                        if !selected.contains(&0) {
                            return None;
                        }
                        *self.pk_index.get(pk)?
                    }
                } else {
                    *self.pk_index.get(pk)?
                };
                at.chunk = *mapping.entry(at.chunk).or_insert_with(|| {
                    let index = snapshot.chunks.len();
                    snapshot.chunks.push(self.chunks[&at.chunk].clone());
                    index
                });
                Some(at)
            })
            .collect();
        let projection = Projection::new(&self.schema, output_fields, ApiKind::Query);
        Ok(GetSnapshot {
            snapshot,
            refs,
            projection,
        })
    }

    pub fn get(&self, pks: &[Pk], output_fields: &[String]) -> Result<QueryResult> {
        Ok(self.prepare_get(pks, output_fields)?.read())
    }

    /// 类型不符的字面量查不到，与 3.x 的主键快路径相同。
    pub fn prepare_get_literals(
        &self,
        literals: &[PkLiteral],
        output_fields: &[String],
    ) -> Result<GetSnapshot> {
        self.prepare_partition_get_literals(literals, output_fields, &[])
    }

    pub fn prepare_partition_get_literals(
        &self,
        literals: &[PkLiteral],
        output_fields: &[String],
        names: &[String],
    ) -> Result<GetSnapshot> {
        let pks: Vec<Pk> = self.literal_pks(literals).collect();
        self.prepare_partition_get(&pks, output_fields, names)
    }

    fn literal_pks<'a>(&self, literals: &'a [PkLiteral]) -> impl Iterator<Item = Pk> + use<'a> {
        let int_pk = self.schema.fields[self.pk_pos].data_type == DataType::Int64;
        literals.iter().filter_map(move |lit| match lit {
            PkLiteral::Int(v) if int_pk => Some(Pk::Int64(*v)),
            PkLiteral::Str(v) if !int_pk => Some(Pk::VarChar(v.clone())),
            _ => None,
        })
    }

    pub fn get_literals(
        &self,
        literals: &[PkLiteral],
        output_fields: &[String],
    ) -> Result<QueryResult> {
        Ok(self.prepare_get_literals(literals, output_fields)?.read())
    }

    /// 数据与位图分别共享，后续覆盖只复制位图，不复制向量或动态字段。
    fn read_metadata(&self) -> ReadSnapshot {
        ReadSnapshot {
            name: self.name.clone(),
            schema: self.schema.clone(),
            pk_pos: self.pk_pos,
            vector_pos: self.vector_pos,
            chunks: Vec::new(),
            indexes: self.indexes.clone(),
            sparse_epoch: (
                Arc::clone(&self.sparse_epoch),
                self.sparse_epoch.load(std::sync::atomic::Ordering::SeqCst),
            ),
            load_state: self.load_state,
            deleted: self.deleted,
            unusable: self.persistent.as_ref().is_some_and(|p| p.poisoned()),
            bm25: Arc::clone(&self.bm25),
        }
    }

    #[allow(clippy::expect_used)] // 持久化块与 visibility 来源在同一次状态写锁内登记/移除。
    pub fn read_snapshot(&self) -> ReadSnapshot {
        let mut snapshot = self.read_metadata();
        if let Some(persistent) = &self.persistent {
            let ranks: HashMap<_, _> = persistent
                .visibility
                .source_order()
                .iter()
                .enumerate()
                .map(|(rank, id)| (*id, rank))
                .collect();
            snapshot.chunks = self
                .chunks
                .values()
                .cloned()
                .map(|mut chunk| {
                    chunk.source_rank = *ranks
                        .get(&chunk.source)
                        .expect("persistent read source is registered");
                    chunk
                })
                .collect();
            snapshot
                .chunks
                .sort_by_key(|chunk| (chunk.source_rank, chunk.row_start));
            return snapshot;
        }
        let mut previous = None;
        let mut rank = 0;
        snapshot.chunks = self
            .chunks
            .values()
            .map(|chunk| {
                if previous.is_some_and(|source| source != chunk.source) {
                    rank += 1;
                }
                previous = Some(chunk.source);
                let mut chunk = chunk.clone();
                chunk.source_rank = rank;
                chunk
            })
            .collect();
        snapshot
    }

    /// 分区有效位复用同一列式读取管线；只重建位图，不复制列、向量或逐行判版本。
    pub fn read_snapshot_with_visibility(
        &self,
        visibility: &crate::storage::visibility::VisibilitySnapshot,
    ) -> Result<ReadSnapshot> {
        let ranks: HashMap<_, _> = visibility
            .source_order
            .iter()
            .enumerate()
            .map(|(rank, &id)| (id, rank))
            .collect();
        let mut snapshot = self.read_metadata();
        for chunk in self.chunks.values() {
            let rank = *ranks
                .get(&chunk.source)
                .ok_or_else(|| EngineError::Storage("selected visibility source missing".into()))?;
            let Some(bits) = visibility.source_bits(chunk.source) else {
                continue;
            };
            let mut chunk = chunk.clone();
            let selected = bits.slice(chunk.row_start, chunk.live.len).ok_or_else(|| {
                EngineError::Storage("selected visibility rows are incomplete".into())
            })?;
            let global = std::mem::replace(&mut chunk.live, selected);
            chunk.global_live = Some(global);
            chunk.source_rank = rank;
            snapshot.chunks.push(chunk);
        }
        snapshot
            .chunks
            .sort_by_key(|chunk| (chunk.source_rank, chunk.row_start));
        Ok(snapshot)
    }

    /// 校验检索目标字段并确定度量。不依赖 load 状态，错误先于 load 与过滤报告。
    pub fn resolve_search_metric(
        &self,
        anns_field: Option<&str>,
        metric_type: Option<&str>,
    ) -> Result<Metric> {
        let pos = resolve_anns_field(&self.schema, self.vector_pos, anns_field)?;
        resolve_field_metric(&self.indexes, &self.schema.fields[pos], metric_type)
    }

    pub fn read_named_snapshot(&self, names: &[String]) -> Result<ReadSnapshot> {
        match self.resolve_partitions(names)? {
            None => Ok(self.read_snapshot()),
            Some(ids) if self.partition_visibility().is_some() => {
                self.read_partition_snapshot(Some(&ids))
            }
            Some(ids) if ids.contains(&0) => Ok(self.read_snapshot()),
            Some(_) => Ok(self.read_metadata()),
        }
    }

    /// 检索的读快照。目标是稀疏字段且指定了分区时按 3.x `_search_sparse` 的分区语义：先全局判版本再剪枝
    /// （0030）；其余与 [`Self::read_named_snapshot`] 相同。目标字段无效时也走后者，错误由度量解析报出。
    pub fn read_search_snapshot(
        &self,
        names: &[String],
        anns_field: Option<&str>,
    ) -> Result<ReadSnapshot> {
        let sparse = resolve_anns_field(&self.schema, self.vector_pos, anns_field)
            .is_ok_and(|pos| self.schema.fields[pos].data_type.is_sparse_vector());
        if !sparse {
            return self.read_named_snapshot(names);
        }
        match self.resolve_partitions(names)? {
            None => Ok(self.read_snapshot()),
            Some(ids) => match self.partition_visibility() {
                Some(visibility) => {
                    self.read_snapshot_with_visibility(&visibility.sparse_selected_snapshot(&ids))
                }
                None if ids.contains(&0) => Ok(self.read_snapshot()),
                None => Ok(self.read_metadata()),
            },
        }
    }

    pub fn partition_count(&self) -> usize {
        self.persistent
            .as_ref()
            .map_or(if self.memory_key.is_some() { 17 } else { 1 }, |p| {
                p.manifest.partitions.len()
            })
    }

    pub fn count_partition(&self, name: &str) -> Result<usize> {
        let exists = self.persistent.as_ref().map_or_else(
            || {
                self.memory_key
                    .as_ref()
                    .map_or(name == "_default", |m| m.registry.id(name).is_some())
            },
            |p| p.manifest.partitions.contains_key(name),
        );
        if !exists {
            return Err(EngineError::PartitionNotFound(name.into()));
        }
        let ids = self.resolve_partitions(&[name.into()])?;
        if let Some(visibility) = self.partition_visibility() {
            Ok(visibility.selected_snapshot(ids.as_deref()).live_count)
        } else {
            Ok(self.count())
        }
    }

    fn partition_visibility(&self) -> Option<&crate::storage::visibility::Visibility> {
        self.persistent
            .as_ref()
            .map(|p| &p.visibility)
            .or_else(|| self.memory_key.as_ref().map(|m| &m.visibility))
    }

    pub fn read_partition_snapshot(&self, selected: Option<&[u32]>) -> Result<ReadSnapshot> {
        let visibility = self.partition_visibility().ok_or_else(|| {
            EngineError::Storage("partition snapshot requires partition state".into())
        })?;
        self.read_snapshot_with_visibility(&visibility.selected_snapshot(selected))
    }

    pub fn resolve_partitions(&self, names: &[String]) -> Result<Option<Vec<u32>>> {
        if names.is_empty() {
            return Ok(None);
        }
        let mut ids = Vec::new();
        if let Some(p) = &self.persistent {
            for name in names {
                if p.manifest.partitions.contains_key(name) {
                    ids.push(p.partitions.id(name).ok_or_else(|| {
                        EngineError::Storage("partition identifier missing".into())
                    })?);
                }
            }
        } else if let Some(memory) = &self.memory_key {
            ids.extend(names.iter().filter_map(|name| memory.registry.id(name)));
        } else if names.iter().any(|name| name == "_default") {
            ids.push(0);
        }
        ids.sort_unstable();
        ids.dedup();
        Ok(Some(ids))
    }

    pub fn search(&self, req: SearchRequest, compute: &Compute) -> Result<SearchResult> {
        self.read_snapshot().search(req, compute)
    }

    #[cfg(test)]
    fn search_in_blocks(
        &self,
        req: SearchRequest,
        compute: &Compute,
        blocking: Blocking,
    ) -> Result<SearchResult> {
        self.read_snapshot()
            .search_in_blocks(req, compute, blocking)
    }

    pub fn require_loaded(&self) -> Result<()> {
        check_loaded(
            &self.name,
            self.load_state,
            self.deleted,
            self.persistent.as_ref().is_some_and(|p| p.poisoned()),
        )
    }

    /// 解出每行的动态字段：`$meta` 列（JSON 对象）与不在 schema 中的列，按列顺序合并。
    ///
    /// 3.x 在解码阶段不会因动态字段报错；本实现新增的错误（0004「决策」）按行记下，
    /// 在该行其余 3.x 检查之后才报告，使同时含两类错误的批次报出与 3.x 相同的错误。
    fn decode_dynamic(&self, batch: &InsertBatch) -> Dynamic {
        let n = batch.num_rows;
        let mut maps = vec![Map::new(); n];
        let mut errors: Vec<Option<String>> = vec![None; n];
        for (name, values) in &batch.columns {
            let is_meta = name == META_FIELD;
            if !is_meta && self.schema.field(name).is_some() {
                continue;
            }
            for row in 0..n {
                if errors[row].is_some() {
                    continue;
                }
                let decoded = if is_meta {
                    self.decode_meta(values, row)
                } else if !self.schema.enable_dynamic_field {
                    // 未开启动态字段时 3.x 只报多余字段的名字，不看它的值。
                    Ok(vec![(name.clone(), Value::Null)])
                } else {
                    to_json(name, values, row).map(|v| vec![(name.clone(), v)])
                };
                match decoded {
                    Ok(entries) => maps[row].extend(entries),
                    Err(e) => errors[row] = Some(e.to_string()),
                }
            }
        }
        Dynamic { maps, errors }
    }

    fn decode_meta(&self, values: &InputValues, row: usize) -> Result<Vec<(String, Value)>> {
        let InputValues::Json(texts) = values.values() else {
            return Err(EngineError::schema(format!(
                "dynamic field {} must carry JSON data",
                py_repr(META_FIELD)
            )));
        };
        if values.is_null(row) {
            return Err(EngineError::schema(format!(
                "dynamic field {} value must be a JSON object",
                py_repr(META_FIELD)
            )));
        }
        let Value::Object(obj) = parse_dynamic_json(META_FIELD, &texts[row])? else {
            return Err(EngineError::schema(format!(
                "dynamic field {} value must be a JSON object",
                py_repr(META_FIELD)
            )));
        };
        if let Some(key) = obj.keys().find(|k| self.schema.field(k).is_some()) {
            return Err(EngineError::schema(format!(
                "dynamic field key {} conflicts with schema field {}",
                py_repr(key),
                py_repr(key)
            )));
        }
        Ok(obj.into_iter().collect())
    }

    /// 3.x 的 `validate_record` 只校验第一个向量字段，其余字段的问题到构建 Arrow 批次才暴露。因此这里在
    /// 全部行校验之后执行，3.x 在 `validate_record` 阶段拒绝的输入报错不变。缺失或 None 的处理是登记的
    /// 差异（0028）：3.x 接受，写入后读取出错。类型和维度的错误优先于任何字段的缺失，与 Arrow 转换失败先于
    /// 这些行被接受一致。
    fn check_other_vectors<'a>(
        &self,
        n: usize,
        input: impl Fn(usize, usize) -> Option<(&'a InputValues, usize)>,
    ) -> Result<()> {
        let mut missing = None;
        for (pos, field) in self.schema.fields.iter().enumerate() {
            if Some(pos) == self.vector_pos || field.data_type != DataType::FloatVector {
                continue;
            }
            let expected = field_dim(field);
            for row in 0..n {
                let valid =
                    input(row, pos).filter(|(values, index)| !input_is_null(values, *index));
                match valid.map(|(values, index)| (values.values(), values, index)) {
                    Some((InputValues::FloatVector { dim, .. }, _, _)) if *dim != expected => {
                        return Err(EngineError::invalid(format!(
                            "Length of item not correct: expected {expected} but got array of size {dim}"
                        )));
                    }
                    Some((InputValues::FloatVector { .. }, _, _)) => {}
                    Some((_, values, index)) => {
                        return Err(EngineError::schema(format!(
                            "vector field {} must be list/tuple, got {}",
                            py_repr(&field.name),
                            py_type_name(values, index)
                        )));
                    }
                    // nullable 的非首向量字段：缺失与 None 写为空值（0038）；非 nullable 仍拒绝（0028）。
                    None if field.nullable => {}
                    None => missing = missing.or(Some(pos)),
                }
            }
        }
        match missing {
            Some(pos) => Err(EngineError::schema(format!(
                "vector field {} missing or None",
                py_repr(&self.schema.fields[pos].name)
            ))),
            None => Ok(()),
        }
    }

    /// 与 3.x `validate_record` 的检查顺序一致：主键、向量、其余字段（schema 顺序）、多余字段。
    /// 3.x `_validate_bm25_input_ownership`：输出字段出现在记录里（列或动态字段的键）就整批拒绝。
    /// 在列长度这类翻译层检查之后、主键与向量缺失这类逐行校验之前。
    fn check_function_outputs(&self, batch: &InsertBatch) -> Result<()> {
        for function in self.bm25.iter() {
            let name = &self.schema.fields[function.output].name;
            let in_meta = || {
                batch
                    .columns
                    .iter()
                    .filter(|(column, _)| column == META_FIELD)
                    .any(|(_, values)| match values.values() {
                        InputValues::Json(rows) => rows.iter().any(|raw| {
                            matches!(crate::json_text::value(raw),
                                Ok(Value::Object(map)) if map.contains_key(name.as_str()))
                        }),
                        InputValues::JsonValues(rows) => rows
                            .iter()
                            .any(|row| row.as_object().is_some_and(|m| m.contains_key(name))),
                        _ => false,
                    })
            };
            if batch.columns.iter().any(|(column, _)| column == name) || in_meta() {
                return Err(EngineError::schema(format!(
                    "BM25 output field {} is generated; provide its source text instead",
                    py_repr(name)
                )));
            }
        }
        Ok(())
    }

    /// 按输入文本生成 BM25 输出列，放进批次。3.x 在补默认值之前生成：文本缺失或为 null 时生成空向量，
    /// 即使之后文本补成默认值。Upsert 没有提供文本列时取请求前该主键的文本（3.x 先合并旧记录再生成）。
    fn generate_function_outputs(&self, batch: &mut InsertBatch, upsert: bool) {
        if self.bm25.is_empty() {
            return;
        }
        let n = batch.num_rows;
        let last = |name: &str| {
            batch
                .columns
                .iter()
                .rev()
                .find(|(c, _)| c == name)
                .map(|(_, v)| v)
        };
        let pk_values = last(&self.schema.fields[self.pk_pos].name);
        let mut generated = Vec::with_capacity(self.bm25.len());
        for function in self.bm25.iter() {
            let input = &self.schema.fields[function.input];
            let supplied = last(&input.name);
            let rows = (0..n)
                .map(|row| {
                    let text = match supplied {
                        Some(values) => input_text(values, row),
                        None if upsert => pk_values
                            .and_then(|values| input_pk(values, row))
                            .and_then(|pk| self.pk_index.get(&pk))
                            .and_then(|at| {
                                column_text(&self.chunks[&at.chunk].columns[function.input], at.row)
                            }),
                        None => None,
                    };
                    let mut pairs =
                        text.map_or_else(Vec::new, |text| function.analyzer.term_frequencies(text));
                    pairs.sort_unstable_by_key(|&(id, _)| id);
                    pairs
                })
                .collect();
            generated.push((
                self.schema.fields[function.output].name.clone(),
                InputValues::SparseFloatVector(rows),
            ));
        }
        batch.columns.extend(generated);
    }

    fn validate_row(
        &self,
        by_name: &HashMap<&str, &InputValues>,
        dynamic: &Dynamic,
        row: usize,
        json_checks: &HashMap<&str, Vec<&InputValues>>,
        source_row: usize,
    ) -> Result<()> {
        let pk = &self.schema.fields[self.pk_pos];
        let primary = resolved_input(pk, by_name.get(pk.name.as_str()).copied(), row)?;
        if !pk.auto_id
            && primary
                .as_ref()
                .is_none_or(|(value, index)| value.is_null(*index))
        {
            return Err(EngineError::schema(format!(
                "primary key {} missing or None",
                py_repr(&pk.name)
            )));
        }
        // 3.x `_find_float_vector`：只有稀疏向量字段时没有这一项检查。nullable 时缺失与 None
        // 都放行（3.x `validate_record`），空值来自紧凑形态、upsert 继承的空行（`Null`）或缺列。
        let vector = self.vector_pos.map(|pos| &self.schema.fields[pos]);
        match vector.map(|vector| (vector, by_name.get(vector.name.as_str()))) {
            None => {}
            Some((vector, None)) if vector.nullable => {}
            Some((vector, Some(other))) if vector.nullable && input_is_null(other, row) => {}
            Some((vector, None)) => {
                return Err(EngineError::schema(format!(
                    "vector field {} missing or None",
                    py_repr(&vector.name)
                )));
            }
            Some((vector, Some(values)))
                if !values.is_null(row)
                    && matches!(values.values(), InputValues::FloatVector { .. }) =>
            {
                let InputValues::FloatVector { dim, .. } = values.values() else {
                    unreachable!("matched FloatVector above");
                };
                if *dim != field_dim(vector) {
                    return Err(EngineError::schema(format!(
                        "vector field {} expected dim {}, got {dim}",
                        py_repr(&vector.name),
                        field_dim(vector)
                    )));
                }
            }
            Some((vector, Some(other))) if input_is_null(other, row) => {
                return Err(EngineError::schema(format!(
                    "vector field {} missing or None",
                    py_repr(&vector.name)
                )));
            }
            Some((vector, Some(other))) => {
                return Err(EngineError::schema(format!(
                    "vector field {} must be list/tuple, got {}",
                    py_repr(&vector.name),
                    py_type_name(other, row)
                )));
            }
        }
        for (i, field) in self.schema.fields.iter().enumerate() {
            // 0004 的坏 JSON 拒绝也适用于被覆盖、掩码或默认值替换的值，但不能抢在本行
            // 主键、向量及前序字段检查之前。Upsert 的合并行只有一行，原始列仍按 source_row 取值。
            if let Some(previous) = json_checks.get(field.name.as_str()) {
                for values in previous {
                    if let InputValues::Json(raw) = values.values() {
                        parse_json(&field.name, &raw[source_row])?;
                    }
                }
            }
            if field.data_type.is_dense_vector() {
                continue;
            }
            // 函数输出由写入生成，3.x 跳过稀疏值校验（FNV 哈希可以是 2^32-1）。
            if field.is_function_output {
                continue;
            }
            // 3.x 对稀疏字段单独检查：None 与缺失同样报「missing」，没有类型无关的 None 检查。
            if field.data_type == DataType::SparseFloatVector {
                match by_name.get(field.name.as_str()) {
                    Some(values) if !input_is_null(values, row) => {
                        check_sparse(field, values.values(), row)?;
                    }
                    _ if field.nullable => {}
                    _ => {
                        return Err(EngineError::schema(format!(
                            "sparse vector field {} missing and not nullable / no default",
                            py_repr(&field.name)
                        )));
                    }
                }
                continue;
            }
            if i == self.pk_pos
                && pk.auto_id
                && let Some(values) = by_name.get(field.name.as_str())
                && input_is_null(values, row)
            {
                continue;
            }
            let Some(values) = by_name.get(field.name.as_str()) else {
                if i == self.pk_pos && pk.auto_id {
                    continue;
                }
                if let Some((value, index)) = resolved_input(field, None, row)? {
                    check_value(field, &value, index)?;
                    continue;
                }
                return Err(EngineError::schema(format!(
                    "{} {} missing and not nullable / no default",
                    if field.data_type == DataType::Array {
                        "ARRAY field"
                    } else {
                        "field"
                    },
                    py_repr(&field.name)
                )));
            };
            let (value, index) = resolved_input(field, Some(values), row)?
                .ok_or_else(|| EngineError::schema("field resolution lost a supplied value"))?;
            if i == self.pk_pos && pk.auto_id && value.is_null(index) {
                continue;
            }
            check_value(field, &value, index)?;
        }
        if let Some(msg) = &dynamic.errors[row] {
            return Err(EngineError::schema(msg.clone()));
        }
        if !self.schema.enable_dynamic_field && !dynamic.maps[row].is_empty() {
            return Err(EngineError::schema(format!(
                "record has fields {} not in schema (enable_dynamic_field is False)",
                py_repr_list(dynamic.maps[row].keys().map(String::as_str))
            )));
        }
        Ok(())
    }
}

impl Collection {
    /// 3.x 的 upsert 先把每条已有记录与补丁合并，未提供的稀疏字段经 `bytes_to_sparse` 解码，全部合并完才校验；
    /// 历史行的字节长度错误因此先于任何一行的校验报出。
    pub(crate) fn decode_inherited_sparse(
        &self,
        supplied: &HashMap<&str, &InputValues>,
        n: usize,
    ) -> Result<()> {
        let inherited: Vec<usize> = self
            .schema
            .fields
            .iter()
            .enumerate()
            .filter(|(_, f)| {
                f.data_type == DataType::SparseFloatVector
                    && !supplied.contains_key(f.name.as_str())
            })
            .map(|(i, _)| i)
            .collect();
        if inherited.is_empty() {
            return Ok(());
        }
        let pk_field = &self.schema.fields[self.pk_pos];
        for row in 0..n {
            let Some(old) = supplied
                .get(pk_field.name.as_str())
                .and_then(|values| input_pk(values, row))
                .and_then(|pk| self.pk_index.get(&pk))
            else {
                continue;
            };
            for &i in &inherited {
                let column = &self.chunks[&old.chunk].columns[i];
                if !column.is_null(old.row)
                    && let ColumnData::SparseFloatVector(rows) = column.values()
                {
                    crate::data::sparse::decode(rows.row(old.row))?;
                }
            }
        }
        Ok(())
    }
}

struct Dynamic {
    /// 每行合并后的动态字段；落盘时由 pyjson 显式按 key 排序。
    maps: Vec<Map<String, Value>>,
    /// 每行解码动态字段时遇到的第一个错误。
    errors: Vec<Option<String>>,
}

/// 测试用：用图完成的叶子数，用来确认检索确实走了图。
#[cfg(test)]
pub(crate) static GRAPH_SEARCHES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// 每段有效行不超过实际 ef 的这么多倍时直接走 FLAT。第 5 步在产品上实测（ef=64）：10 万行与 25 万行的段，
/// 图与 FLAT 都在有效行约 5 万处持平，与段大小无关（0041「第 5 步」）。
const GRAPH_FLAT_FACTOR: usize = 800;

/// 图检索的距离计算预算是有效行数的这么多倍；超出时改走 FLAT，最坏多花的代价不超过一次 FLAT 扫描。
const GRAPH_BUDGET_PER_ROW: u64 = 1;

/// 一个已提交源的整段向量与范数（0047「同源向量连续存放」）。
pub(crate) struct SourceView {
    pub(crate) values: FloatBuf,
    pub(crate) norms: FloatBuf,
    pub(crate) dim: usize,
}

/// 核对一个已提交源按 `row_start` 升序给出的各块，取出整段向量与范数：
/// - 第 i 块的 `row_start` 恰为 `i × CHUNK_ROWS`、每块至多 `CHUNK_ROWS` 行（不变量 1、2），按除法由段内行号
///   定位块与块内行号依赖它；
/// - 各块的向量视图属于同一缓冲区，起点恰为 `row_start × 维度`；范数视图同样，起点为 `row_start × 向量列数`；
/// - 缓冲区恰好覆盖整个源。
///
/// 不满足时返回 None。这只能由构造错误引起：检索这一段改走 FLAT，建图报存储错误。
pub(crate) fn source_view<'a>(
    chunks: impl IntoIterator<Item = (usize, &'a ChunkData)>,
    field_pos: usize,
    norm_stride: usize,
) -> Option<SourceView> {
    let mut whole: Option<SourceView> = None;
    let mut rows = 0_usize;
    for (i, (row_start, data)) in chunks.into_iter().enumerate() {
        if row_start != rows || Some(row_start) != i.checked_mul(CHUNK_ROWS) {
            return None;
        }
        let ColumnData::FloatVector { dim, values } = data.columns.get(field_pos)?.values() else {
            return None;
        };
        let view = whole.get_or_insert_with(|| SourceView {
            values: values.whole(),
            norms: data.norms.whole(),
            dim: *dim,
        });
        let n = data.seqs.len();
        if n > CHUNK_ROWS
            || *dim != view.dim
            || !values.same_buffer(&view.values)
            || !data.norms.same_buffer(&view.norms)
            || Some(values.offset()) != row_start.checked_mul(*dim)
            || Some(values.len()) != n.checked_mul(*dim)
            || Some(data.norms.offset()) != row_start.checked_mul(norm_stride)
            || Some(data.norms.len()) != n.checked_mul(norm_stride)
        {
            return None;
        }
        rows = rows.checked_add(n)?;
    }
    let view = whole?;
    (Some(view.values.len()) == rows.checked_mul(view.dim)
        && Some(view.norms.len()) == rows.checked_mul(norm_stride))
    .then_some(view)
}

/// 一个用图检索的已提交段（0041 第 4 步）。
struct GraphSegment {
    graph: Arc<crate::hnsw::Graph>,
    /// 段内各块在快照块表中的下标，按段内起始行升序；第 i 块从段内第 `i × CHUNK_ROWS` 行起（[`source_view`]）。
    parts: Vec<usize>,
    vectors: SourceView,
    /// 段内存活（且通过过滤）的行数；等于物理行数时检索不设过滤。
    valid: usize,
    all_live: bool,
    ef: usize,
}

#[derive(Default)]
struct GraphPlan {
    segments: Vec<GraphSegment>,
    /// 与快照块表等长：已由图检索的块，FLAT 扫描跳过。
    excluded: Vec<bool>,
}

/// 选出用图检索的段：字段有 HNSW 定义且检索参数可解析，段已建好与本次度量一致的图，块与向量布局通过
/// [`source_view`] 的核对，并且有效行多于实际 ef 的 [`GRAPH_FLAT_FACTOR`] 倍。实际 ef 为 `min(max(ef, take), 有效行)`（0041
/// 「已确认的取舍」第 7 项）；有效行不超过窗口时必走 FLAT，与 3.x 相同。其余数据照旧走 FLAT。
#[allow(clippy::too_many_arguments)]
fn graph_plan(
    indexes: &[IndexSpec],
    chunks: &[Chunk],
    field: &FieldSchema,
    field_pos: usize,
    norm_stride: usize,
    metric: Metric,
    params: &Map<String, Value>,
    take: usize,
) -> GraphPlan {
    let mut plan = GraphPlan::default();
    if !indexes
        .iter()
        .any(|s| s.field_name == field.name && crate::index::uses_hnsw_graph(&s.index_type))
    {
        return plan;
    }
    let Some(ef) = crate::hnsw::search_ef(params) else {
        return plan;
    };
    let mut by_source: BTreeMap<SourceId, Vec<usize>> = BTreeMap::new();
    for (i, chunk) in chunks.iter().enumerate() {
        if chunk.generation == 0 {
            by_source.entry(chunk.source).or_default().push(i);
        }
    }
    plan.excluded = vec![false; chunks.len()];
    for mut parts in by_source.into_values() {
        parts.sort_by_key(|&i| chunks[i].row_start);
        let Some(graph) = chunks[parts[0]].data.graphs.get(field_pos) else {
            continue;
        };
        let mut next = 0;
        let mut valid = 0;
        for &i in &parts {
            let chunk = &chunks[i];
            if chunk.row_start != next {
                next = usize::MAX;
                break;
            }
            next += chunk.live.len;
            valid += chunk.live.count_live();
        }
        if graph.metric() != metric || next != graph.rows() as usize {
            continue;
        }
        let used = ef.max(take).min(valid);
        if valid <= used.saturating_mul(GRAPH_FLAT_FACTOR) {
            continue;
        }
        let Some(vectors) = source_view(
            parts
                .iter()
                .map(|&i| (chunks[i].row_start, &*chunks[i].data)),
            field_pos,
            norm_stride,
        ) else {
            continue;
        };
        for &i in &parts {
            plan.excluded[i] = true;
        }
        plan.segments.push(GraphSegment {
            graph,
            parts,
            vectors,
            valid,
            all_live: valid == next,
            ef: used,
        });
    }
    plan
}

/// 每个「查询 × 段」一个叶子任务，在计算池上执行，不拿锁（0005）。超出距离预算、或图返回不足前
/// take 名（不可达的点、过滤后剩下的行在图上不连通）的叶子在本任务内改为扫描该段（与 FLAT 同一打分与
/// 位置全序）。查询按 [`graph_queries_per_wave`] 分波提交，每波结束即并入 `tops`，同时存活的候选数与
/// 查询条数无关（0005「查询组分波提交」）。
#[allow(clippy::too_many_arguments)]
fn search_graphs(
    chunks: &[Chunk],
    plan: &GraphPlan,
    field_pos: usize,
    norms: NormSlot,
    queries: &[flat::Query],
    take: usize,
    compute: &Compute,
    tops: &mut [TopK],
) {
    struct GraphLeaf {
        query: usize,
        segment: usize,
        top: Option<TopK>,
    }
    let metric = plan.segments[0].graph.metric();
    let run = |leaf: &mut GraphLeaf| {
        let segment = &plan.segments[leaf.segment];
        let query = &queries[leaf.query];
        let mut top = TopK::new(metric, take);
        // graph_plan 已核对第 i 块从段内第 i × CHUNK_ROWS 行起。
        let locate = |row: u32| {
            let row = row as usize;
            (segment.parts[row / CHUNK_ROWS], row % CHUNK_ROWS)
        };
        let live = |row: u32| {
            let (chunk, local) = locate(row);
            chunks[chunk].live.get(local)
        };
        let searched = crate::hnsw::Vectors::new(
            &segment.vectors.values,
            &segment.vectors.norms,
            segment.vectors.dim,
            norms.stride,
            norms.ordinal,
        )
        .map(|vectors| {
            crate::hnsw::with_scratch(|scratch| {
                segment.graph.search(
                    query,
                    vectors,
                    take.min(segment.ef),
                    segment.ef,
                    if segment.all_live { None } else { Some(&live) },
                    Some(GRAPH_BUDGET_PER_ROW.saturating_mul(segment.valid as u64)),
                    scratch,
                )
            })
        });
        // 有效行多于 GRAPH_FLAT_FACTOR 倍 ef（graph_plan），图返回不足 take.min(ef) 条只能是图没走到：与 FLAT 一样补足。
        match searched {
            Some(crate::hnsw::Search::Hits(hits)) if hits.len() >= take.min(segment.ef) => {
                #[cfg(test)]
                GRAPH_SEARCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                for (score, row) in hits {
                    let (chunk, local) = locate(row);
                    let c = &chunks[chunk];
                    top.push(score, || {
                        RankedRow::dense(
                            c.source_rank,
                            RowRef {
                                order: row_order(c, local),
                                chunk,
                                row: local,
                            },
                        )
                    });
                }
            }
            // 超出预算、图返回不足，或块布局意外不连续：这一段改为 FLAT 扫描。
            _ => {
                let block: Vec<Segment> = segment
                    .parts
                    .iter()
                    .map(|&chunk| Segment {
                        chunk,
                        rows: 0..chunks[chunk].live.len,
                    })
                    .collect();
                scan(
                    chunks,
                    &block,
                    field_pos,
                    norms,
                    std::slice::from_ref(query),
                    std::slice::from_mut(&mut top),
                );
            }
        }
        top.shrink();
        leaf.top = Some(top);
    };
    let per_wave = graph_queries_per_wave(compute.threads(), plan.segments.len(), take);
    for wave in (0..queries.len()).step_by(per_wave) {
        let wave = wave..queries.len().min(wave + per_wave);
        let mut leaves: Vec<GraphLeaf> = wave
            .flat_map(|query| {
                (0..plan.segments.len()).map(move |segment| GraphLeaf {
                    query,
                    segment,
                    top: None,
                })
            })
            .collect();
        compute.for_each(&mut leaves, run);
        for leaf in leaves {
            if let Some(top) = leaf.top {
                tops[leaf.query].absorb(top);
            }
        }
    }
}

/// 图检索每波提交的查询数：至少填满计算池，在候选预算内再多放；叶子的 TopK 攒到 keep 个候选才筛一次，
/// 一波同时存活的候选数不超过 max(只填满计算池时的数量, [`WAVE_CANDIDATES`])，与查询条数无关。
fn graph_queries_per_wave(threads: usize, segments: usize, take: usize) -> usize {
    let segments = segments.max(1);
    let fill = threads.div_ceil(segments).max(1);
    let keep = take.saturating_mul(2).max(64);
    fill.max(WAVE_CANDIDATES / segments.saturating_mul(keep))
}

/// 每个行块的计算量约为这么多个浮点数，维度至少按 [`DIM_FLOOR`] 计（0005，由基准调整）。
pub(crate) const BLOCK_ELEMS: usize = 1 << 20;

/// MemTable 尾合并的块行数上限（0048）：不含稀疏字段时保持 `(BLOCK_ELEMS / 维度).max(1)`；
/// 含稀疏字段时再以 [`CHUNK_ROWS`] 封顶，`Collection::merge_tail` 与 `MemTable::merge_tail` 共用。
pub(crate) fn tail_merge_limit(schema: &CollectionSchema) -> usize {
    let limit = (BLOCK_ELEMS / crate::data::max_vector_dim(schema)).max(1);
    if schema.fields.iter().any(|f| f.data_type.is_sparse_vector()) {
        limit.min(CHUNK_ROWS)
    } else {
        limit
    }
}

/// 已提交块的行数（0047）：恢复、flush 与 compaction 都按它切块，块的大小因而与数据怎样进入内存无关。
/// 同一源的块按 `row_start` 首尾相接，除最后一块外都恰为这个行数。
#[cfg(not(feature = "filter-parallel-test"))]
pub(crate) const CHUNK_ROWS: usize = 8192;
/// 隔离构建取小块，使测试的小数据也落在多块布局上，走到切块、发布重映射与多块读路径（同 0045 的最小粒度）。
#[cfg(feature = "filter-parallel-test")]
pub(crate) const CHUNK_ROWS: usize = 8;

// compaction 逐块写出一个输出：块长是写入分片的整数倍时，写入的调用序列与整批写入相同，文件逐字节一致
// （`parquet_file::SegmentWriter`）。隔离构建的小块只要求整除分片，不要求文件逐字节一致。
#[cfg(not(feature = "filter-parallel-test"))]
const _: () = assert!(CHUNK_ROWS.is_multiple_of(crate::storage::parquet_file::WRITE_SLICE_ROWS));
#[cfg(feature = "filter-parallel-test")]
const _: () = assert!(crate::storage::parquet_file::WRITE_SLICE_ROWS.is_multiple_of(CHUNK_ROWS));

/// 扫描顺序上连续的一段行。
struct Segment {
    chunk: usize,
    rows: std::ops::Range<usize>,
}

/// 按扫描顺序把全部行切成每块 `rows_per_block` 行（最后一块可以更少）；块可以跨 chunk，
/// 也可以落在 chunk 内部，一次大批量写入的 chunk 同样能并行。
/// `excluded` 中为真的块（已由 HNSW 图检索的段，0041）不扫描；为空时扫描全部。
fn row_blocks(chunks: &[Chunk], rows_per_block: usize, excluded: &[bool]) -> Vec<Vec<Segment>> {
    let mut blocks = Vec::new();
    let mut current = Vec::new();
    let mut filled = 0;
    for (chunk, c) in chunks.iter().enumerate() {
        if excluded.get(chunk).copied().unwrap_or(false) {
            continue;
        }
        let mut start = 0;
        while start < c.live.len {
            let end = c.live.len.min(start + rows_per_block - filled);
            current.push(Segment {
                chunk,
                rows: start..end,
            });
            filled += end - start;
            start = end;
            if filled == rows_per_block {
                blocks.push(std::mem::take(&mut current));
                filled = 0;
            }
        }
    }
    if !current.is_empty() {
        blocks.push(current);
    }
    blocks
}

/// 行块内一次交给各查询组复用的存活行数：128 维时一段 32 KiB，留在 L1 / L2 缓存中。
const TILE_ROWS: usize = 64;

/// 一波至少允许的查询组数（0005「查询组分波提交」）：一组的工作量已超过 [`WAVE_ELEMS`] 时也照此提交，
/// 再多时批量检索只快约 5%，后到请求的等待却随之线性增长。
const MIN_WAVE_GROUPS: usize = 4;

/// 一波中每个线程分到的工作量上限，单位为「查询 × 行 × 维」的元素数。数据少或维度低时一组查询只有
/// 零点几毫秒，按固定组数分波会把时间花在波末等待上；按工作量放大则一波的时长大致固定，与线程数无关，
/// 后到请求的等待因此有界。取值是批量耗时与这个等待的折中（0005「查询组分波提交」）。
const WAVE_ELEMS: usize = 1 << 26;

/// 按工作量切分行块、计算一波的组数时维度的下限：更低的维度上，每对向量的耗时主要是与维度无关的部分。
const DIM_FLOOR: usize = 32;

/// 一波最多的查询组数。
fn max_wave_groups(threads: usize, scanned: usize, dim: usize) -> usize {
    let group = flat::BATCH
        .saturating_mul(scanned.max(1))
        .saturating_mul(dim.max(DIM_FLOOR));
    MIN_WAVE_GROUPS.max(WAVE_ELEMS.saturating_mul(threads) / group)
}

/// 查询切片时按线程数的几倍凑叶子任务：各任务耗时不一时，先做完的线程还有任务可取。
const LEAVES_PER_THREAD: usize = 2;

/// 一波中各叶子任务同时持有的候选总数的预算（0005「查询组分波提交」）。
const WAVE_CANDIDATES: usize = 1 << 19;

/// 每波提交的查询组数：至少填满计算池；在候选预算内再多放几组（不超过 `most`，见 [`max_wave_groups`]），
/// 让一个行块读入一次供更多查询使用。同时存活的候选数因此与查询条数无关，
/// 且不超过 max(填满计算池所需, [`WAVE_CANDIDATES`])。
fn groups_per_wave(threads: usize, blocks: usize, take: usize, most: usize) -> usize {
    let blocks = blocks.max(1);
    let fill = threads.div_ceil(blocks).max(1);
    // TopK 攒到这么多候选才筛一次（见 TopK::push）。
    let keep = take.saturating_mul(2).max(64);
    let budget = WAVE_CANDIDATES / flat::BATCH.saturating_mul(blocks).saturating_mul(keep);
    fill.max(budget.min(most))
}

/// 把一波查询切成连续的几片，片数为 min(组数, ⌈[`LEAVES_PER_THREAD`] × 线程数 ÷ 块数⌉)：块数少时，
/// 「片 × 行块」的叶子任务仍能填满计算池（0005「查询组分波提交」）。每片的起点对齐到
/// [`flat::BATCH`] 的倍数（`wave.start` 本身对齐），查询的分组与逐组扫描时相同。
fn wave_slices(
    wave: std::ops::Range<usize>,
    threads: usize,
    blocks: usize,
) -> impl Iterator<Item = std::ops::Range<usize>> {
    let groups = wave.len().div_ceil(flat::BATCH);
    let leaves = threads.saturating_mul(LEAVES_PER_THREAD);
    let slices = groups.min(leaves.div_ceil(blocks.max(1))).max(1);
    // 各片的组数相差至多 1：第 i 片从第 ⌊i × 组数 ÷ 片数⌋ 组开始。
    let at = move |i: usize| (wave.start + i * groups / slices * flat::BATCH).min(wave.end);
    (0..slices).map(move |i| at(i)..at(i + 1))
}

/// 检索的行块切分。
#[derive(Clone, Copy)]
#[cfg_attr(test, derive(Debug))]
enum Blocking {
    /// 基础行数（[`BLOCK_ELEMS`] ÷ 维度，维度至少按 [`DIM_FLOOR`] 计），检索时由 [`scoped_rows_per_block`] 按 take 与查询条数放大。
    Auto(usize),
    /// 每块固定行数、每波至多 [`MIN_WAVE_GROUPS`] 组：测试用来覆盖各种块边界与分波。
    #[cfg(test)]
    Fixed(usize),
}

/// 每个 top-k 覆盖的行数与 take 之比的下限（0005「top-k 的范围」）。
const ROWS_PER_TAKE: usize = 64;

/// 合并或收尾排序的候选数达到这么多时才放到计算池上；更少时调度开销超过收益（0005「top-k 的范围」）。
const PARALLEL_MERGE_MIN: usize = 1 << 15;

/// 实际的每块行数（0005「top-k 的范围」）：每条查询在每个块上各有一个 top-k，块内剪枝的门槛是块内第
/// take 名；块只比 take 大几倍时，大部分行都要进入候选，候选又挤占每波的预算、拖长串行合并。
/// 因此块至少是 take 的 [`ROWS_PER_TAKE`] 倍，但块数不少于 ⌈线程数 ÷ 查询组数⌉：查询组少时
/// 只靠行块填满计算池，查询组多时 [`wave_slices`] 按查询切片即可。
fn scoped_rows_per_block(
    base: usize,
    take: usize,
    scanned: usize,
    threads: usize,
    queries: usize,
) -> usize {
    let groups = queries.div_ceil(flat::BATCH).max(1);
    let min_blocks = threads.max(1).div_ceil(groups).max(1);
    base.max(
        take.saturating_mul(ROWS_PER_TAKE)
            .min(scanned.div_ceil(min_blocks)),
    )
}

/// 块数不变，把行数均分到各块：否则末块可能只有零头，扫它的线程早早空转。
fn even_blocks(scanned: usize, rows_per_block: usize) -> usize {
    let blocks = scanned.div_ceil(rows_per_block).max(1);
    scanned.div_ceil(blocks).max(1)
}

/// 把一波叶子任务的结果并入 `tops`（这一波的查询，第一条的下标为 `start`）。候选多时按查询并行：
/// 每个合并任务独占一条查询的结果与它在各块上的部分，结果与串行合并相同（[`TopK::absorb`]）。
fn merge_leaves(
    compute: &Compute,
    tops: &mut [TopK],
    start: usize,
    leaves: Vec<Leaf<'_>>,
    blocks: usize,
    take: usize,
) {
    if blocks.saturating_mul(take).saturating_mul(tops.len()) < PARALLEL_MERGE_MIN {
        for leaf in leaves {
            for (i, top) in leaf.tops.into_iter().enumerate() {
                tops[leaf.queries.start - start + i].absorb(top);
            }
        }
        return;
    }
    struct Merge<'a> {
        target: &'a mut TopK,
        parts: Vec<TopK>,
    }
    let mut merges: Vec<Merge<'_>> = tops
        .iter_mut()
        .map(|target| Merge {
            target,
            parts: Vec::with_capacity(blocks),
        })
        .collect();
    for leaf in leaves {
        for (i, top) in leaf.tops.into_iter().enumerate() {
            merges[leaf.queries.start - start + i].parts.push(top);
        }
    }
    compute.for_each(&mut merges, |merge| {
        for part in std::mem::take(&mut merge.parts) {
            merge.target.absorb(part);
        }
    });
}

/// 候选多时在计算池上完成各查询的最终筛选与排序（[`TopK::settle`]），每个任务独占一段查询。
fn settle_all(compute: &Compute, tops: &mut [TopK], take: usize) {
    if tops.len() < 2 || tops.len().saturating_mul(take) < PARALLEL_MERGE_MIN {
        return;
    }
    let per_task = tops.len().div_ceil(compute.threads().max(1));
    let mut parts: Vec<&mut [TopK]> = tops.chunks_mut(per_task).collect();
    compute.for_each(&mut parts, |part| part.iter_mut().for_each(TopK::settle));
}

/// 一个叶子任务：一片查询在一个行块上各自的前 k 名。
struct Leaf<'a> {
    /// 这一片查询在请求中的下标区间。
    queries: std::ops::Range<usize>,
    block: &'a [Segment],
    tops: Vec<TopK>,
}

/// 目标向量字段的范数在 `ChunkData.norms` 中的位置（`行号 * stride + ordinal`）。
#[derive(Clone, Copy)]
struct NormSlot {
    ordinal: usize,
    stride: usize,
}

/// 为一片查询扫描一个行块中的存活行，候选交给各自的 [`TopK`]。不足 [`flat::BATCH`] 条时逐条
/// 打分；满一组及以上见 [`scan_tiled`]。
fn scan(
    chunks: &[Chunk],
    block: &[Segment],
    field_pos: usize,
    norms: NormSlot,
    queries: &[flat::Query],
    tops: &mut [TopK],
) {
    if queries.len() >= flat::BATCH {
        return scan_tiled(chunks, block, field_pos, norms, queries, tops);
    }
    for seg in block {
        let chunk = &chunks[seg.chunk];
        let (dim, values, valid) = vector_values(&chunk.columns[field_pos]);
        let chunk_norms: &[f32] = &chunk.norms;
        let live_rows = || {
            seg.rows
                .clone()
                .filter(|row| chunk.live.get(*row) && valid.is_none_or(|v| v.get(*row)))
                .map(|row| {
                    (
                        row,
                        &values[row * dim..(row + 1) * dim],
                        chunk_norms[row * norms.stride + norms.ordinal],
                    )
                })
        };
        let at = |row| {
            RankedRow::dense(
                chunk.source_rank,
                RowRef {
                    order: row_order(chunk, row),
                    chunk: seg.chunk,
                    row,
                },
            )
        };
        for (query, top) in queries.iter().zip(tops.iter_mut()) {
            for (row, candidate, norm) in live_rows() {
                top.push(query.score(candidate, norm), || at(row));
            }
        }
    }
}

/// 满一组及以上查询时，存活行按 [`TILE_ROWS`] 行一小段收集，这一段依次交给每个查询组打分
/// （[`flat::score_tile`]）：从内存读入的候选向量留在缓存中供全部查询组复用。每条查询仍按扫描
/// 顺序看到全部存活行，推入各自 [`TopK`] 的先后与逐组扫描相同，结果逐位不变。
fn scan_tiled(
    chunks: &[Chunk],
    block: &[Segment],
    field_pos: usize,
    norms: NormSlot,
    queries: &[flat::Query],
    tops: &mut [TopK],
) {
    // 行号与候选分开存放：候选整段交给 flat::score_tile。
    let mut rows: Vec<usize> = Vec::with_capacity(TILE_ROWS);
    let mut candidates: Vec<flat::Candidate> = Vec::with_capacity(TILE_ROWS);
    let mut scores = [[0.0; flat::BATCH]; TILE_ROWS];
    let mut packed = flat::PackedTile::default();
    let mut packed_scores = [[0.0; flat::PACK]; TILE_ROWS.div_ceil(flat::PACK)];
    for seg in block {
        let chunk = &chunks[seg.chunk];
        let (dim, values, valid) = vector_values(&chunk.columns[field_pos]);
        let chunk_norms: &[f32] = &chunk.norms;
        let at = |row| {
            RankedRow::dense(
                chunk.source_rank,
                RowRef {
                    order: row_order(chunk, row),
                    chunk: seg.chunk,
                    row,
                },
            )
        };
        let mut flush = |rows: &mut Vec<usize>, candidates: &mut Vec<flat::Candidate>| {
            debug_assert_eq!(rows.len(), candidates.len());
            if flat::PackedTile::pays_off(dim, queries.len()) {
                packed.pack(dim, candidates);
                let scores = &mut packed_scores[..rows.len().div_ceil(flat::PACK)];
                for (query, top) in queries.iter().zip(tops.iter_mut()) {
                    flat::score_packed(query, &packed, scores);
                    for (rows, scores) in rows.chunks(flat::PACK).zip(scores.iter()) {
                        if top.rejects_all(scores) {
                            continue;
                        }
                        for (&row, &score) in rows.iter().zip(scores) {
                            top.push(score, || at(row));
                        }
                    }
                }
                rows.clear();
                candidates.clear();
                return;
            }
            for (qs, ts) in queries
                .chunks(flat::BATCH)
                .zip(tops.chunks_mut(flat::BATCH))
            {
                if let Ok(batch) = <&[flat::Query; flat::BATCH]>::try_from(qs) {
                    let scores = &mut scores[..candidates.len()];
                    flat::score_tile(batch, candidates, scores);
                    for (&row, scores) in rows.iter().zip(scores.iter()) {
                        for (top, &score) in ts.iter_mut().zip(scores) {
                            top.push(score, || at(row));
                        }
                    }
                } else {
                    for (query, top) in qs.iter().zip(ts.iter_mut()) {
                        for (&row, candidate) in rows.iter().zip(candidates.iter()) {
                            top.push(query.score(candidate.vector, candidate.norm), || at(row));
                        }
                    }
                }
            }
            rows.clear();
            candidates.clear();
        };
        let mut push = |row: usize| {
            rows.push(row);
            candidates.push(flat::Candidate {
                vector: &values[row * dim..(row + 1) * dim],
                norm: chunk_norms[row * norms.stride + norms.ordinal],
            });
            if rows.len() == TILE_ROWS {
                flush(&mut rows, &mut candidates);
            }
        };
        // 有效位的判断提到循环外：非 nullable 列的热循环与引入空向量之前相同（0038 的服务器对照）。
        match valid {
            None => seg
                .rows
                .clone()
                .filter(|row| chunk.live.get(*row))
                .for_each(&mut push),
            Some(valid) => seg
                .rows
                .clone()
                .filter(|row| chunk.live.get(*row) && valid.get(*row))
                .for_each(&mut push),
        }
        flush(&mut rows, &mut candidates);
    }
}

/// MemTable 块缓存路线的过滤（0048 第 2 步、0050 支柱 4）：
/// 整棵树满足 `PythonEquiv` 白名单时先在独立词法作用域内走列式块过滤（零 `DynamicRow`、零 Python 解释器）；
/// 任一块返回 `None`（如 `int64 > 2^53` 与浮点比较或可空 `In` 块含 null）时退出作用域释放 `_admission`/`_serial`
/// 守卫、不改动块有效位，无缝落回下方原有的 Python `RecordFilter` 分段并行/串行路径（仍复用 MemTable 倒排缓存）；
/// 仅当 Python 路径报错时才返回 false 交给 `build_memtable_fallback` 按行位次报出第一个错误。
fn filter_memtable_blocks(
    chunks: &mut [Chunk],
    mem_active: &[usize],
    filter: &crate::filter::RecordFilter,
    compute: &Compute,
    grain: FilterGrain,
) -> bool {
    let total: usize = mem_active
        .iter()
        .map(|&i| chunks[i].live.count_live())
        .sum();
    if total == 0 {
        return true;
    }
    if filter.supports_columnar() {
        let active: Vec<usize> = mem_active
            .iter()
            .copied()
            .filter(|&i| chunks[i].live.any_live())
            .collect();
        let leaf_rows = grain.leaf_rows(total, compute.threads());
        let mut leaves: Vec<std::ops::Range<usize>> = Vec::new();
        let (mut start, mut rows) = (0, 0);
        for (end, &i) in active.iter().enumerate() {
            rows += chunks[i].live.count_live();
            if rows >= leaf_rows {
                leaves.push(start..end + 1);
                (start, rows) = (end + 1, 0);
            }
        }
        if start < active.len() {
            leaves.push(start..active.len());
        }
        let try_parallel = total >= grain.min_rows && leaves.len() >= grain.min_leaves.max(1);
        if try_parallel && let Some(_admission) = compute.admit_filter(grain.max_requests) {
            let mut leaf_tasks: Vec<FilterLeaf> = leaves
                .into_iter()
                .map(|tasks| FilterLeaf { tasks, masks: None })
                .collect();
            {
                let chunks_ref: &[Chunk] = chunks;
                let active_ref = &active;
                compute.for_each_paced(&mut leaf_tasks, |leaf| {
                    leaf.masks = active_ref[leaf.tasks.clone()]
                        .iter()
                        .map(|&i| {
                            filter.evaluate_chunk(&chunks_ref[i].columns, &chunks_ref[i].live)
                        })
                        .collect();
                });
            }
            if leaf_tasks.iter().all(|leaf| leaf.masks.is_some()) {
                for leaf in leaf_tasks {
                    if let Some(masks) = leaf.masks {
                        for (&i, mask) in active[leaf.tasks].iter().zip(masks) {
                            chunks[i].live = mask;
                        }
                    }
                }
                #[cfg(test)]
                ADMISSION_HELD_AT_END
                    .with(|held| held.set(compute.admit_filter(grain.max_requests).is_none()));
                return true;
            }
            // 退出作用域释放 `_admission` 后再落入 Python 路径。
        } else {
            let _serial = compute.serial_filter();
            let masks: Option<Vec<SourceBits>> = active
                .iter()
                .map(|&i| filter.evaluate_chunk(&chunks[i].columns, &chunks[i].live))
                .collect();
            if let Some(masks) = masks {
                #[cfg(test)]
                SERIAL_COUNTED.with(|n| n.set(Some(compute.serial_filter_count())));
                for (i, mask) in active.into_iter().zip(masks) {
                    chunks[i].live = mask;
                }
                return true;
            }
            // 退出作用域释放 `_serial` 且不污染 `SERIAL_COUNTED` 后再落入 Python 路径。
        }
    }
    let seg_rows = grain.python_rows(total, compute.threads()).max(1);
    let n_parts = total.div_ceil(seg_rows);
    let try_parallel = total >= grain.min_rows && n_parts >= grain.min_leaves.max(1);
    if try_parallel && let Some(_admission) = compute.admit_filter(grain.max_requests) {
        let mut rows: Vec<(usize, usize)> = Vec::with_capacity(total);
        for &i in mem_active {
            rows.extend(chunks[i].live.live_rows().map(|row| (i, row)));
        }
        struct Part {
            range: std::ops::Range<usize>,
            mask: Option<SourceBits>,
        }
        let mut parts: Vec<Part> = (0..rows.len())
            .step_by(seg_rows)
            .map(|start| Part {
                range: start..rows.len().min(start + seg_rows),
                mask: None,
            })
            .collect();
        {
            let chunks_ref: &[Chunk] = chunks;
            let rows_ref: &[(usize, usize)] = &rows;
            compute.for_each_paced(&mut parts, |part| {
                part.mask = filter
                    .evaluate(&dynamic_rows(chunks_ref, &rows_ref[part.range.clone()]))
                    .ok();
            });
        }
        if parts.iter().any(|part| part.mask.is_none()) {
            return false;
        }
        for part in parts {
            let Some(mask) = part.mask else {
                return false;
            };
            clear_rows(
                chunks,
                rows[part.range]
                    .iter()
                    .enumerate()
                    .filter(|&(j, _)| !mask.get(j))
                    .map(|(_, &loc)| loc),
            );
        }
        #[cfg(test)]
        ADMISSION_HELD_AT_END
            .with(|held| held.set(compute.admit_filter(grain.max_requests).is_none()));
        return true;
    }
    let _serial = compute.serial_filter();
    for &i in mem_active {
        #[cfg(test)]
        SERIAL_COUNTED.with(|n| n.set(Some(compute.serial_filter_count())));
        let rows: Vec<(usize, usize)> = chunks[i].live.live_rows().map(|row| (i, row)).collect();
        let keep = match filter.evaluate(&dynamic_rows(chunks, &rows)) {
            Ok(bits) => bits,
            Err(_) => return false,
        };
        clear_rows(
            chunks,
            rows.into_iter()
                .enumerate()
                .filter(|&(j, _)| !keep.get(j))
                .map(|(_, loc)| loc),
        );
    }
    true
}

/// MemTable 稀疏检索的原路线（0030、0031、0048）：按行位次列出全部存活行 → 解码 → 过滤 → 规范化 →
/// 检查负 top_k → 整体构建临时倒排。读取未改动的快照块 `chunks`，不受新路线部分过滤影响。
#[allow(clippy::too_many_arguments)]
fn build_memtable_fallback(
    chunks: &[Chunk],
    mem_active: &[usize],
    field_pos: usize,
    is_bm25: bool,
    record_filter: Option<&crate::filter::RecordFilter>,
    compute: &Compute,
    is_negative_top_k: bool,
) -> Result<(Vec<(usize, usize)>, crate::sparse_index::Postings)> {
    use crate::data::sparse;
    use crate::sparse_index::{self, Postings};
    let mut locations: Vec<(usize, usize)> = mem_active
        .iter()
        .flat_map(|&i| chunks[i].live.live_rows().map(move |row| (i, row)))
        .collect();
    locations.sort_unstable_by_key(|&(i, row)| row_order(&chunks[i], row));
    let decoded = locations
        .iter()
        .map(|&(i, row)| {
            let column = &chunks[i].columns[field_pos];
            match column.values() {
                _ if column.is_null(row) => Ok(Vec::new()),
                ColumnData::SparseFloatVector(rows) => sparse::decode(rows.row(row)),
                _ => Err(EngineError::Storage(
                    "sparse field column lost its type".into(),
                )),
            }
        })
        .collect::<Result<Vec<_>>>()?;
    let keep = match record_filter {
        Some(filter) => {
            let _serial = compute.serial_filter();
            #[cfg(test)]
            SERIAL_COUNTED.with(|n| n.set(Some(compute.serial_filter_count())));
            Some(filter.evaluate(&dynamic_rows(chunks, &locations))?)
        }
        None => None,
    };
    // BM25 的倒排不规范化、不校验（3.x `SparseInvertedIndex.build`）。
    let normalized = if is_bm25 {
        decoded
    } else {
        decoded
            .iter()
            .map(|pairs| sparse::normalize(pairs, true).map_err(EngineError::InvalidArgument))
            .collect::<Result<Vec<_>>>()?
    };
    // 3.x 的 MemTable 只要有行就打分（不看过滤结果）。
    if is_negative_top_k && !locations.is_empty() {
        return Err(negative_top_k());
    }
    let kept = normalized
        .iter()
        .enumerate()
        .filter(|(index, _)| keep.as_ref().is_none_or(|bits| bits.get(*index)))
        .map(|(index, pairs)| (index as u32, pairs.as_slice()));
    let built = if is_bm25 {
        sparse_index::build_bm25(kept, normalized.len())
    } else {
        Postings::build(kept)
    };
    Ok((locations, built))
}

/// MemTable 块缓存路线的 BM25 IDF（仅测试对拍基准使用）。
#[cfg(test)]
fn memtable_bm25_idf(
    source: &crate::sparse_index::Bm25Source,
    live_mem: &[(usize, &crate::sparse_index::Postings)],
    chunks: &[Chunk],
    queries: &[Vec<(u32, f32)>],
    compute: &Compute,
) -> Vec<Vec<Option<f32>>> {
    let mut index: HashMap<u32, usize> = HashMap::new();
    let mut terms: Vec<(u32, usize)> = Vec::new();
    for query in queries {
        for &(dim, _) in query {
            index.entry(dim).or_insert_with(|| {
                let pos = terms.len();
                terms.push((dim, 0));
                pos
            });
        }
    }
    if !terms.is_empty() {
        // 预先判断每块是否掩码全满（等于收录行），避免每个查询词重复整图比较。
        let masks: Vec<(&crate::sparse_index::Postings, Option<&SourceBits>)> = live_mem
            .iter()
            .map(|&(i, built)| {
                let mask = &chunks[i].live;
                let filter = (built.included() != Some(mask)).then_some(mask);
                (built, filter)
            })
            .collect();
        compute.for_each(&mut terms, |(dim, df)| {
            *df = masks
                .iter()
                .map(|&(built, mask)| built.term_df(*dim, mask))
                .sum();
        });
    }
    queries
        .iter()
        .map(|query| {
            query
                .iter()
                .map(|&(dim, _)| source.idf_from_df(terms[index[&dim]].1))
                .collect()
        })
        .collect()
}

/// 一个稀疏打分单元（仅测试对拍基准使用）。
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn score_sparse_unit(
    built: &crate::sparse_index::Postings,
    query: &[(u32, f32)],
    source: Option<(&crate::sparse_index::Bm25Source, &[Option<f32>])>,
    live: impl Fn(u32) -> bool,
    at: impl Fn(u32) -> (usize, RowRef),
    scratch: &mut crate::sparse_index::Scratch,
    top: &mut TopK,
) {
    use crate::sparse_index;
    let mut emit = |row: u32, score: sparse_index::Score, distance: f32| {
        top.push(distance, || {
            let (rank, at) = at(row);
            RankedRow::sparse(rank, score, at)
        });
    };
    match source {
        Some((source, idf)) => {
            sparse_index::score_bm25(built, source, idf, query, live, scratch, |row, score| {
                emit(row, score, -(score.exact as f32))
            })
        }
        None => sparse_index::score(built, query, live, scratch, |row, score| {
            emit(row, score, score.exact as f32)
        }),
    }
}

/// 数据源序号只存在于本次检索候选中，不扩大存活主键索引的行引用。
///
/// 稀疏检索（0030）在数据源名次与行位置之间还有两层：3.x 每个源内按 double 分数取前 k、并列时保持
/// 插入 dict 的先后（首个命中的查询维度序号），之后各源按 float32 距离稳定合并。稠密检索两层都为 0，
/// 次序不变。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct RankedRow {
    source_rank: usize,
    /// 分数降序的键（[`descending_key`]）：IP 是 double 分数，BM25 是 float32 分数。
    exact: u64,
    first_hit: u32,
    at: RowRef,
}

impl RankedRow {
    fn dense(source_rank: usize, at: RowRef) -> Self {
        Self {
            source_rank,
            exact: 0,
            first_hit: 0,
            at,
        }
    }

    fn sparse(source_rank: usize, score: crate::sparse_index::Score, at: RowRef) -> Self {
        Self {
            source_rank,
            exact: descending_key(score.exact),
            first_hit: score.first_hit,
            at,
        }
    }
}

/// 浮点数降序的整数键，小者在前。对有限值与无穷随数值单调：BM25 的分数可以为负（手工改写的负 tf）。
/// 分数不会是 -0.0（累加从 `0.0 +` 开始），NaN 的次序已登记为差异（0031）。
fn descending_key(value: f64) -> u64 {
    let bits = value.to_bits();
    let ascending = if bits >> 63 == 1 {
        !bits
    } else {
        bits | (1 << 63)
    };
    !ascending
}

/// 一条查询的前 `take` 个结果，按 (分数的名次, 行的位置) 这一全序排列。
///
/// 扫描物理行时位次不一定递增：同代覆盖会复用旧位次。
/// 所有叶子与归并都使用同一全序，因而结果与按该全序串行排序一致，且不依赖任务完成顺序。
/// 只保留可能进入前 `take` 个的候选，不收集全部分数。
struct TopK {
    metric: Metric,
    take: usize,
    candidates: Vec<(f32, RankedRow)>,
    /// 已确定的第 `take` 名；不排在它前面的候选不可能进入结果。
    bound: Option<(f32, RankedRow)>,
}

impl TopK {
    fn new(metric: Metric, take: usize) -> Self {
        Self {
            metric,
            take,
            candidates: Vec::new(),
            bound: None,
        }
    }

    /// 一组分数是否全都严格差于已确定的第 `take` 名；NaN 与并列不算，交给 [`Self::push`] 判定。
    #[inline(always)]
    fn rejects_all(&self, scores: &[f32; flat::PACK]) -> bool {
        let Some((bound, _)) = self.bound else {
            return false;
        };
        // 不短路，整组一次比较。
        if self.metric.higher_is_better() {
            scores.iter().fold(true, |all, s| all & (*s < bound))
        } else {
            scores.iter().fold(true, |all, s| all & (*s > bound))
        }
    }

    #[inline(always)]
    fn push(&mut self, score: f32, pos: impl FnOnce() -> RankedRow) -> bool {
        if self.take == 0 {
            return false;
        }
        // 非 NaN 严格更差的分数直接跳过，省去 `flat::rank` 与源内位次读取；
        // NaN 与并列（含 ±0）均使 `<` / `>` 为 false，落入 `flat::rank` 与完整位置判定。
        if let Some(b) = self.bound {
            let worse = if self.metric.higher_is_better() {
                score < b.0
            } else {
                score > b.0
            };
            if worse {
                return false;
            }
            let rank = flat::rank(self.metric, score, b.0);
            if rank.is_gt() {
                return false;
            }
            let pos = pos();
            if rank.is_eq() && pos >= b.1 {
                return false;
            }
            self.candidates.push((score, pos));
        } else {
            self.candidates.push((score, pos()));
        }
        // 攒够一批再筛，均摊每个候选的筛选代价（保持稠密检索既有候选预算合同不变）。
        if self.candidates.len() >= self.take.saturating_mul(2).max(64) {
            self.shrink();
        }
        true
    }

    /// 当前已确定的 BM25 正分数下界（`bound` 存放 `-score`）；未凑满 `take` 或下界非正/非有限时返回 `0.0`。
    #[inline]
    fn current_prune_threshold(&self) -> f32 {
        debug_assert_eq!(self.metric, Metric::Bm25);
        if self.take == 0 {
            return 0.0;
        }
        match self.bound {
            Some((dist, _)) => {
                let score = -dist;
                if score > 0.0 && score.is_finite() {
                    score
                } else {
                    0.0
                }
            }
            None => 0.0,
        }
    }

    /// 在 BM25 写入新候选后收紧 `bound` 并返回最新正分数下界。
    /// `eager` 为真（当前尚无正阈值）时凑满 `take` 即收紧，否则按 `take + max(take / 4, 1)` 批量收紧。
    #[inline]
    fn tighten_prune_threshold(&mut self, eager: bool) -> f32 {
        debug_assert_eq!(self.metric, Metric::Bm25);
        let k = self.take;
        if k == 0 {
            return 0.0;
        }
        if self.bound.is_none() && self.candidates.len() == k {
            let metric = self.metric;
            self.candidates
                .select_nth_unstable_by(k - 1, |a, b| order(metric, a, b));
            self.bound = Some(self.candidates[k - 1]);
        } else {
            let limit = if eager {
                k
            } else {
                k.saturating_add((k / 4).max(1))
            };
            if self.candidates.len() > limit {
                self.shrink();
            }
        }
        self.current_prune_threshold()
    }

    /// 只留前 `take` 个，并记下第 `take` 名。
    fn shrink(&mut self) {
        let k = self.take;
        if k == 0 {
            self.candidates.clear();
        } else if self.candidates.len() > k {
            let metric = self.metric;
            self.candidates
                .select_nth_unstable_by(k - 1, |a, b| order(metric, a, b));
            self.candidates.truncate(k);
            self.bound = Some(self.candidates[k - 1]);
        }
    }

    /// 并入另一部分行的前 `take` 名。结果与推入的先后无关：被跳过的候选前面总有至少 `take` 个更好的。
    fn absorb(&mut self, other: TopK) {
        for (score, pos) in other.candidates {
            self.push(score, || pos);
        }
    }

    /// 先在计算池上完成 [`TopK::finish`] 的筛选与排序，之后的 `finish` 只需检查一遍有序。
    fn settle(&mut self) {
        self.shrink();
        let metric = self.metric;
        self.candidates.sort_unstable_by(|a, b| order(metric, a, b));
    }

    fn finish(mut self) -> Vec<(f32, RankedRow)> {
        self.shrink();
        let metric = self.metric;
        // 位置各不相同，全序下没有相等的元素，不稳定排序即可。
        self.candidates.sort_unstable_by(|a, b| order(metric, a, b));
        self.candidates
    }
}

/// 3.x 的分组候选窗口：`max(end × group_size × 3, end × 10)`，有范围参数时再不小于 `end × 5`。
/// 窗口属于结果的一部分（排名靠前的候选被少数几组占满时，后面的组取不到）。
/// 乘法在 i128 上饱和，极大值只是让候选集不设上限；`TopK` 惰性分配，不会按它预留内存。
fn group_window(end: usize, size: i64, ranged: bool) -> usize {
    let end = end as i128;
    let mut window = end
        .saturating_mul(i128::from(size))
        .saturating_mul(3)
        .max(end.saturating_mul(10));
    if ranged {
        window = window.max(end.saturating_mul(5));
    }
    usize::try_from(window.max(0)).unwrap_or(usize::MAX)
}

/// 动态键 `key` 是否在投影内：只有这时才进候选行，才可能盖掉同名的虚拟列。
fn dynamic_key_visible(schema: &CollectionSchema, projection: &Projection, key: &str) -> bool {
    schema.enable_dynamic_field
        && (projection.all_dynamic || projection.dynamic_keys.iter().any(|k| k == key))
}

/// [`group_order`] 的范围参数：`blank` 时每行都按空值分组（同名字段已被 boost 链剥掉）。
struct GroupWindow {
    groups: usize,
    offset: usize,
    limit: usize,
    blank: bool,
}

/// [`ReadSnapshot::boosted_hits`] 的输入。
struct BoostInput<'a> {
    ranked: Vec<Vec<(f32, RankedRow)>>,
    compiled: CompiledBoost<'a>,
    metric: Metric,
    projection: &'a Projection,
    group: Option<(&'a GroupBy, usize)>,
    end: usize,
    offset: usize,
    limit: usize,
    keep: usize,
    chained: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum GroupKey<'a> {
    Null,
    Bool(bool),
    Int(i64),
    Str(&'a str),
}

fn group_key(column: &ColumnData, row: usize) -> GroupKey<'_> {
    if column.is_null(row) {
        return GroupKey::Null;
    }
    match column.values() {
        ColumnData::Bool(v) => GroupKey::Bool(v[row]),
        ColumnData::Int8(v) => GroupKey::Int(i64::from(v[row])),
        ColumnData::Int16(v) => GroupKey::Int(i64::from(v[row])),
        ColumnData::Int32(v) => GroupKey::Int(i64::from(v[row])),
        ColumnData::Int64(v) => GroupKey::Int(v[row]),
        ColumnData::VarChar(v) => GroupKey::Str(&v[row]),
        _ => unreachable!("group_by_field type was validated"),
    }
}

/// 3.x `_apply_group_by` 加 offset 切片：按距离顺序归组，每组保留前 `size` 条，
/// `strict` 时丢弃条数不等于 `size` 的组，取前 `groups` 个组并按组展平；
/// offset 为正时在展平后的命中上取 `[offset, offset + limit)`，为 0 时不再截断。
/// 空值是独立的一组。`size` 不为正时每组都留不下命中，结果为空。
fn group_order(
    chunks: &[Chunk],
    ranked: &[RowRef],
    pos: usize,
    group: &GroupBy,
    window: GroupWindow,
) -> Vec<usize> {
    let GroupWindow {
        groups,
        offset,
        limit,
        blank,
    } = window;
    let size = i128::from(group.size);
    let mut index: HashMap<GroupKey<'_>, usize> = HashMap::new();
    let mut members: Vec<Vec<usize>> = Vec::new();
    for (i, at) in ranked.iter().enumerate() {
        let key = if blank {
            GroupKey::Null
        } else {
            group_key(&chunks[at.chunk].columns[pos], at.row)
        };
        let slot = *index.entry(key).or_insert_with(|| {
            members.push(Vec::new());
            members.len() - 1
        });
        if (members[slot].len() as i128) < size {
            members[slot].push(i);
        }
    }
    let mut order = Vec::new();
    let mut kept = 0;
    for hits in &members {
        if kept >= groups {
            break;
        }
        if group.strict && hits.len() as i128 != size {
            continue;
        }
        order.extend_from_slice(hits);
        kept += 1;
    }
    if offset > 0 {
        order = order.into_iter().skip(offset).take(limit).collect();
    }
    order
}

fn order(metric: Metric, a: &(f32, RankedRow), b: &(f32, RankedRow)) -> std::cmp::Ordering {
    flat::rank(metric, a.0, b.0).then_with(|| a.1.cmp(&b.1))
}

/// 检索字段的向量与有效位。nullable 列的空行不参与检索（0038，与稀疏检索跳过空行一致）。
fn vector_values(column: &ColumnData) -> (usize, &[f32], Option<&crate::data::Validity>) {
    match column.values() {
        ColumnData::FloatVector { dim, values } => (*dim, values, column.validity()),
        // resolve_anns_field 只返回 FLOAT_VECTOR 字段的下标。
        _ => unreachable!("anns field column must be FLOAT_VECTOR"),
    }
}

fn input_pk(values: &InputValues, row: usize) -> Option<Pk> {
    if values.is_null(row) {
        return None;
    }
    match values.values() {
        InputValues::Int(v) => Some(Pk::Int64(v[row])),
        InputValues::Str(v) => Some(Pk::VarChar(v[row].clone())),
        InputValues::JsonValues(v) => v[row]
            .as_i64()
            .map(Pk::Int64)
            .or_else(|| v[row].as_str().map(|v| Pk::VarChar(v.to_owned()))),
        _ => None,
    }
}

/// BM25 输入值：只有字符串参与分词（3.x `BM25Expr` 把非字符串当作没有文本）。
fn input_text(values: &InputValues, row: usize) -> Option<&str> {
    if values.is_null(row) {
        return None;
    }
    match values.values() {
        InputValues::Str(v) => Some(v[row].as_str()),
        InputValues::JsonValues(v) => v[row].as_str(),
        _ => None,
    }
}

fn column_text(column: &ColumnData, row: usize) -> Option<&str> {
    match column {
        ColumnData::Nullable { values, validity } => validity
            .get(row)
            .then(|| column_text(values, row))
            .flatten(),
        ColumnData::VarChar(v) => Some(v[row].as_str()),
        _ => None,
    }
}

fn input_row(values: &InputValues, row: usize) -> InputValues {
    match values {
        InputValues::Array(rows) => InputValues::Array(vec![rows[row].clone()]),
        InputValues::Null(_) => InputValues::Null(1),
        InputValues::JsonValues(v) => InputValues::JsonValues(vec![v[row].clone()]),
        InputValues::Nullable { values, validity } => {
            if validity.get(row) {
                input_row(values, row)
            } else {
                InputValues::Null(1)
            }
        }
        InputValues::Bool(v) => InputValues::Bool(vec![v[row]]),
        InputValues::Int(v) => InputValues::Int(vec![v[row]]),
        InputValues::Float(v) => InputValues::Float(vec![v[row]]),
        InputValues::Str(v) => InputValues::Str(vec![v[row].clone()]),
        InputValues::Json(v) => InputValues::Json(vec![v[row].clone()]),
        InputValues::FloatVector { dim, values } => InputValues::FloatVector {
            dim: *dim,
            values: values[row * dim..(row + 1) * dim].to_vec(),
        },
        InputValues::SparseFloatVector(rows) => {
            InputValues::SparseFloatVector(vec![rows[row].clone()])
        }
    }
}

/// 存储列的一行作为写入值。稀疏行按 3.x partial upsert 的 `bytes_to_sparse` 解码，长度不对时报错。
pub(crate) fn input_from_column(column: &ColumnData, row: usize) -> Result<InputValues> {
    Ok(match column {
        ColumnData::Array(array) => InputValues::Array(vec![Some(array.input(row))]),
        ColumnData::Nullable { values, validity } => {
            if validity.get(row) {
                input_from_column(values, row)?
            } else {
                InputValues::Null(1)
            }
        }
        ColumnData::Bool(v) => InputValues::Bool(vec![v[row]]),
        ColumnData::Int8(v) => InputValues::Int(vec![i64::from(v[row])]),
        ColumnData::Int16(v) => InputValues::Int(vec![i64::from(v[row])]),
        ColumnData::Int32(v) => InputValues::Int(vec![i64::from(v[row])]),
        ColumnData::Int64(v) => InputValues::Int(vec![v[row]]),
        ColumnData::Float(v) => InputValues::Float(vec![f64::from(v[row])]),
        ColumnData::Double(v) => InputValues::Float(vec![v[row]]),
        ColumnData::VarChar(v) => InputValues::Str(vec![v[row].clone()]),
        ColumnData::Json(v) => InputValues::Json(vec![v[row].clone()]),
        ColumnData::FloatVector { dim, values } => InputValues::FloatVector {
            dim: *dim,
            values: values[row * dim..(row + 1) * dim].to_vec(),
        },
        ColumnData::SparseFloatVector(rows) => {
            InputValues::SparseFloatVector(vec![crate::data::sparse::decode(rows.row(row))?])
        }
    })
}

pub(crate) fn input_from_column_all(column: &ColumnData) -> Result<InputValues> {
    Ok(match column {
        ColumnData::Array(array) => {
            InputValues::Array((0..array.len()).map(|row| Some(array.input(row))).collect())
        }
        ColumnData::Nullable { values, validity } => InputValues::Nullable {
            values: Box::new(input_from_column_all(values)?),
            validity: validity.clone(),
        },
        ColumnData::Bool(v) => InputValues::Bool(v.clone()),
        ColumnData::Int8(v) => InputValues::Int(v.iter().map(|x| i64::from(*x)).collect()),
        ColumnData::Int16(v) => InputValues::Int(v.iter().map(|x| i64::from(*x)).collect()),
        ColumnData::Int32(v) => InputValues::Int(v.iter().map(|x| i64::from(*x)).collect()),
        ColumnData::Int64(v) => InputValues::Int(v.clone()),
        ColumnData::Float(v) => InputValues::Float(v.iter().map(|x| f64::from(*x)).collect()),
        ColumnData::Double(v) => InputValues::Float(v.clone()),
        ColumnData::VarChar(v) => InputValues::Str(v.clone()),
        ColumnData::Json(v) => InputValues::Json(v.clone()),
        ColumnData::FloatVector { dim, values } => InputValues::FloatVector {
            dim: *dim,
            values: values.to_vec(),
        },
        ColumnData::SparseFloatVector(rows) => InputValues::SparseFloatVector(
            rows.rows()
                .map(crate::data::sparse::decode)
                .collect::<Result<_>>()?,
        ),
    })
}

fn pk_at(column: &ColumnData, row: usize) -> Pk {
    match column {
        ColumnData::Int64(v) => Pk::Int64(v[row]),
        ColumnData::VarChar(v) => Pk::VarChar(v[row].clone()),
        // schema 校验保证主键列只能是 INT64 或 VARCHAR。
        _ => unreachable!("primary key column must be INT64 or VARCHAR"),
    }
}

fn parse_dynamic_json(field: &str, text: &[u8]) -> Result<Value> {
    parse_json(field, text)
}

fn parse_json(field: &str, text: &[u8]) -> Result<Value> {
    crate::json_text::value(text).map_err(|e| {
        EngineError::schema(format!(
            "field {} value is not valid JSON: {e}",
            py_repr(field)
        ))
    })
}

/// 不在 schema 中的列作为动态字段时的 JSON 值。
fn to_json(name: &str, values: &InputValues, row: usize) -> Result<Value> {
    Ok(match values {
        InputValues::Array(rows) => match &rows[row] {
            None => Value::Null,
            Some(items) => Value::Array(
                (0..items.len())
                    .map(|i| to_json(name, items, i))
                    .collect::<Result<_>>()?,
            ),
        },
        InputValues::Null(_) => Value::Null,
        InputValues::JsonValues(v) => v[row].clone(),
        InputValues::Nullable { values, validity } => {
            if validity.get(row) {
                to_json(name, values, row)?
            } else {
                if matches!(values.values(), InputValues::Json(_)) {
                    to_json(name, values, row)?;
                }
                Value::Null
            }
        }
        InputValues::Bool(v) => Value::Bool(v[row]),
        InputValues::Int(v) => Value::from(v[row]),
        InputValues::Float(v) => json_number(name, v[row])?,
        InputValues::Str(v) => Value::String(v[row].clone()),
        InputValues::Json(v) => parse_dynamic_json(name, &v[row])?,
        InputValues::FloatVector { dim, values } => Value::Array(
            values[row * dim..(row + 1) * dim]
                .iter()
                .map(|x| json_number(name, f64::from(*x)))
                .collect::<Result<_>>()?,
        ),
        // 3.x 的 dict 经 `json.dumps` 把整数键写成字符串。
        InputValues::SparseFloatVector(rows) => Value::Object(
            rows[row]
                .iter()
                .map(|&(dim, weight)| Ok((dim.to_string(), json_number(name, f64::from(weight))?)))
                .collect::<Result<_>>()?,
        ),
    })
}

fn json_number(name: &str, v: f64) -> Result<Value> {
    serde_json::Number::from_f64(v)
        .map(Value::Number)
        .ok_or_else(|| {
            EngineError::schema(format!(
                "field {} value {} is not representable in JSON",
                py_repr(name),
                py_float_repr(v)
            ))
        })
}

/// 3.x `_DTYPE_PYTHON_CHECK` 与 VARCHAR 长度检查。
fn check_value(field: &FieldSchema, values: &InputValues, row: usize) -> Result<()> {
    if field.data_type == DataType::Array {
        if values.is_null(row) {
            return if field.nullable {
                Ok(())
            } else {
                Err(EngineError::schema(format!(
                    "ARRAY field {} missing and not nullable / no default",
                    py_repr(&field.name)
                )))
            };
        }
        let len = crate::data::array::row_len(values, row).ok_or_else(|| {
            EngineError::schema(format!(
                "ARRAY field {} must be list/tuple, got {}",
                py_repr(&field.name),
                py_type_name(values, row)
            ))
        })?;
        if let Some(max) = field.max_capacity
            && (len as i128) > i128::from(max)
        {
            return Err(EngineError::schema(format!(
                "ARRAY field {} has {len} elements, exceeds max_capacity={max}",
                py_repr(&field.name)
            )));
        }
        return Ok(());
    }
    if values.is_null(row) {
        return if field.nullable {
            Ok(())
        } else {
            Err(EngineError::schema(format!(
                "field {} is None but not nullable",
                py_repr(&field.name)
            )))
        };
    }
    if let InputValues::JsonValues(values) = values {
        let value = &values[row];
        let integer = value
            .as_number()
            .filter(|n| !n.as_str().contains(['.', 'e', 'E']));
        let ok = match field.data_type {
            DataType::Bool => value.is_boolean(),
            DataType::Int64 => {
                integer.is_some_and(|n| !field.is_partition_key || n.as_i64().is_some())
            }
            DataType::Int8 => integer
                .and_then(|n| n.as_i64())
                .is_some_and(|v| i8::try_from(v).is_ok()),
            DataType::Int16 => integer
                .and_then(|n| n.as_i64())
                .is_some_and(|v| i16::try_from(v).is_ok()),
            DataType::Int32 => integer
                .and_then(|n| n.as_i64())
                .is_some_and(|v| i32::try_from(v).is_ok()),
            DataType::Float | DataType::Double => value.is_number(),
            DataType::VarChar => {
                if let Some(text) = value.as_str() {
                    if let Some(max) = field.max_length
                        && text.chars().count() as i64 > max
                    {
                        return Err(EngineError::schema(format!(
                            "VARCHAR field {} value length {} exceeds max_length={max}",
                            py_repr(&field.name),
                            text.chars().count()
                        )));
                    }
                    true
                } else {
                    false
                }
            }
            DataType::Json => true,
            DataType::Geometry => value.as_str().is_some_and(crate::geometry::is_valid),
            DataType::Timestamptz => {
                let micros = integer.and_then(|n| n.as_i64()).ok_or_else(|| {
                    EngineError::invalid("Python int too large to convert to C long")
                })?;
                crate::timestamptz::check_micros(micros)?;
                true
            }
            DataType::Array => unreachable!("ARRAY has separate outer validation"),
            DataType::FloatVector | DataType::SparseFloatVector => false,
        };
        return if ok {
            Ok(())
        } else {
            // key 的宽整数在 P1 拒绝，诊断仍保留 Python int 的十进制文本。
            // 只处理本片新增 key；非 key 的既有默认值诊断不在这里改动。
            let value_repr = if field.is_partition_key {
                integer
                    .map(|n| {
                        n.as_i64()
                            .map_or_else(|| n.as_str().to_owned(), |n| n.to_string())
                    })
                    .unwrap_or_else(|| py_json_repr(value))
            } else {
                py_json_repr(value)
            };
            Err(EngineError::schema(format!(
                "field {} value {} does not match dtype {}",
                py_repr(&field.name),
                value_repr,
                field.data_type.qualified()
            )))
        };
    }
    let values = values.values();
    let ok = match (field.data_type, values) {
        (DataType::Bool, InputValues::Bool(_)) => true,
        (DataType::Int8, InputValues::Int(v)) => i8::try_from(v[row]).is_ok(),
        (DataType::Int16, InputValues::Int(v)) => i16::try_from(v[row]).is_ok(),
        (DataType::Int32, InputValues::Int(v)) => i32::try_from(v[row]).is_ok(),
        (DataType::Int64, InputValues::Int(_)) => true,
        (DataType::Timestamptz, InputValues::Int(v)) => {
            crate::timestamptz::check_micros(v[row])?;
            true
        }
        // 原始 gRPC 把字符串放进 VARCHAR 槽（type 21）时，3.x 由引擎按 schema 解析：越界报 1，其余解析失败按类型不符报 6。
        (DataType::Timestamptz, InputValues::Str(v)) => match crate::timestamptz::parse(&v[row]) {
            Ok(_) => true,
            Err(error @ EngineError::InvalidArgument(_)) => return Err(error),
            Err(_) => false,
        },
        (DataType::Float | DataType::Double, InputValues::Int(_) | InputValues::Float(_)) => true,
        (DataType::VarChar, InputValues::Str(v)) => {
            if let Some(max) = field.max_length {
                let len = v[row].chars().count();
                if i64::try_from(len).is_ok_and(|l| l > max) {
                    return Err(EngineError::schema(format!(
                        "VARCHAR field {} value length {len} exceeds max_length={max}",
                        py_repr(&field.name)
                    )));
                }
            }
            true
        }
        (DataType::Geometry, InputValues::Str(v)) => crate::geometry::is_valid(&v[row]),
        (DataType::Json, InputValues::Json(v)) => {
            // JSON 的 null 在 3.x 中即 None。
            if parse_json(&field.name, &v[row])?.is_null() && !field.nullable {
                return Err(EngineError::schema(format!(
                    "field {} is None but not nullable",
                    py_repr(&field.name)
                )));
            }
            true
        }
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(EngineError::schema(format!(
            "field {} value {} does not match dtype {}",
            py_repr(&field.name),
            py_value_repr(values, row),
            field.data_type.qualified()
        )))
    }
}

/// 保存可能在 Upsert/default 处理时被替换的原始 JSON，在字段校验阶段再报告错误。
fn retain_masked_json<'a>(
    supplied: &HashMap<&'a str, &'a InputValues>,
    checks: &mut HashMap<&'a str, Vec<&'a InputValues>>,
) {
    for (&name, &values) in supplied {
        if matches!(values, InputValues::Nullable { values, .. } if matches!(values.as_ref(), InputValues::Json(_)))
        {
            checks.entry(name).or_default().push(values);
        }
    }
}

/// JSON null 只允许首尾的四种 JSON 空白；不解析普通 JSON，也不把畸形文本视为空值。
fn json_text_is_null(text: &[u8]) -> bool {
    let whitespace = |byte: &u8| matches!(byte, b' ' | b'\t' | b'\n' | b'\r');
    let start = text
        .iter()
        .position(|byte| !whitespace(byte))
        .unwrap_or(text.len());
    text[start..]
        .strip_prefix(b"null")
        .is_some_and(|suffix| suffix.iter().all(whitespace))
}

fn input_is_null(values: &InputValues, row: usize) -> bool {
    let semantic = match values.values() {
        // 存在性探测只识别 JSON null；畸形文本视为非空，由后续字段类型/JSON 校验拒绝。
        // 这样主键/向量存在性检查不会提前报告 JSON 错误；被掩码替换的值另由 json_checks 检查。
        InputValues::Json(v) => json_text_is_null(&v[row]),
        InputValues::JsonValues(v) => v[row].is_null(),
        InputValues::Null(_) => true,
        _ => false,
    };
    semantic || values.is_null(row)
}

fn resolved_input<'a>(
    field: &FieldSchema,
    values: Option<&'a InputValues>,
    row: usize,
) -> Result<Option<(std::borrow::Cow<'a, InputValues>, usize)>> {
    if let Some(values) = values
        && !input_is_null(values, row)
    {
        return Ok(Some((std::borrow::Cow::Borrowed(values.values()), row)));
    }
    if let Some(default) = field.default_value.as_ref().filter(|v| !v.is_null()) {
        return Ok(Some((
            std::borrow::Cow::Owned(InputValues::JsonValues(vec![default.clone()])),
            0,
        )));
    }
    if values.is_some() || field.nullable {
        return Ok(Some((std::borrow::Cow::Owned(InputValues::Null(1)), 0)));
    }
    Ok(None)
}

fn convert_optional(
    field: &FieldSchema,
    values: Option<&InputValues>,
    n: usize,
) -> Result<ColumnData> {
    // nullable 向量整列转换，不逐行克隆；空行的值槽清零，不保留调用方放在那里的值（0038）。
    if field.nullable
        && let Some(InputValues::Nullable {
            values: inner,
            validity,
        }) = values
        && let InputValues::FloatVector { dim, values: data } = inner.as_ref()
    {
        let valid: Vec<bool> = (0..n).map(|row| validity.get(row)).collect();
        let expected = field_dim(field);
        // 有效行的 dim 已由 validate_row / check_other_vectors 检查；全部为空的列不看 dim（3.x 按
        // schema 的 dim 补零），这里按 schema 的 dim 重建，不能把别的 dim 存进列里。
        let (dim, mut data) = if *dim == expected {
            (*dim, data.clone())
        } else if valid.iter().all(|v| !v) {
            (expected, vec![0.0; n.saturating_mul(expected)])
        } else {
            return Err(EngineError::schema(format!(
                "vector field {} expected dim {expected}, got {dim}",
                py_repr(&field.name)
            )));
        };
        for (row, _) in valid.iter().enumerate().filter(|(_, v)| !**v) {
            data[row * dim..(row + 1) * dim].fill(0.0);
        }
        return Ok(ColumnData::FloatVector {
            dim,
            values: data.into(),
        }
        .with_validity(&valid));
    }
    if let Some(values) = values
        && !matches!(
            values,
            InputValues::Nullable { .. } | InputValues::Null(_) | InputValues::JsonValues(_)
        )
    {
        let contains_null = if let InputValues::Array(rows) = values {
            rows.iter().any(Option::is_none)
        } else if let InputValues::Json(raw) = values {
            raw.iter().any(|text| json_text_is_null(text))
        } else {
            false
        };
        if !contains_null {
            return convert_nonnull(field, values);
        }
    }
    let mut column = ColumnData::empty(field);
    for row in 0..n {
        let (input, index) = resolved_input(field, values, row)?.ok_or_else(|| {
            EngineError::schema(format!(
                "field {} missing and not nullable / no default",
                py_repr(&field.name)
            ))
        })?;
        let converted = if input.is_null(index) {
            if !field.nullable {
                return Err(EngineError::schema(format!(
                    "field {} is None but not nullable",
                    py_repr(&field.name)
                )));
            }
            ColumnData::nulls(field, 1)
        } else if field.data_type == DataType::Array {
            crate::data::array::convert(field, &input_row(&input, index))?
        } else if let InputValues::JsonValues(values) = input.as_ref() {
            let value = &values[index];
            let concrete = if field.data_type == DataType::Json {
                // 默认值沿用 0004 已登记的 JSON 顶层标量/字符串规则。
                InputValues::Json(vec![crate::pyjson::dumps_unicode(value).into_bytes()])
            } else {
                match value {
                    Value::Bool(v) => InputValues::Bool(vec![*v]),
                    Value::String(v) => InputValues::Str(vec![v.clone()]),
                    Value::Number(v) if !v.as_str().contains(['.', 'e', 'E']) => {
                        InputValues::Int(vec![v.as_i64().ok_or_else(|| {
                            EngineError::invalid("Python int too large to convert to C long")
                        })?])
                    }
                    Value::Number(v) => InputValues::Float(vec![v.as_f64().ok_or_else(|| {
                        EngineError::invalid("float value cannot be represented")
                    })?]),
                    _ => return Err(EngineError::schema("invalid default value type")),
                }
            };
            convert_nonnull(field, &concrete)?
        } else {
            convert_nonnull(field, &input_row(&input, index))?
        };
        column.push_row(&converted, 0);
    }
    Ok(column)
}

/// 校验通过后按字段类型转换为存储列。
fn convert_nonnull(field: &FieldSchema, values: &InputValues) -> Result<ColumnData> {
    if field.data_type == DataType::Array {
        return crate::data::array::convert(field, values);
    }
    let mismatch = || {
        EngineError::schema(format!(
            "field {} values do not match dtype {}",
            py_repr(&field.name),
            field.data_type.qualified()
        ))
    };
    Ok(match (field.data_type, values) {
        (DataType::Bool, InputValues::Bool(v)) => ColumnData::Bool(v.clone()),
        (DataType::Int8, InputValues::Int(v)) => ColumnData::Int8(narrow(v).ok_or_else(mismatch)?),
        (DataType::Int16, InputValues::Int(v)) => {
            ColumnData::Int16(narrow(v).ok_or_else(mismatch)?)
        }
        (DataType::Int32, InputValues::Int(v)) => {
            ColumnData::Int32(narrow(v).ok_or_else(mismatch)?)
        }
        (DataType::Int64, InputValues::Int(v)) => ColumnData::Int64(v.clone()),
        (DataType::Timestamptz, InputValues::Int(v)) => {
            v.iter()
                .try_for_each(|&micros| crate::timestamptz::check_micros(micros))?;
            ColumnData::Int64(v.clone())
        }
        (DataType::Timestamptz, InputValues::Str(v)) => ColumnData::Int64(
            v.iter()
                .map(|text| crate::timestamptz::parse(text))
                .collect::<Result<_>>()?,
        ),
        // 3.x 以 float32 存 FLOAT、float64 存 DOUBLE；整数由 pyarrow 转换，不能精确表示时报错。
        (DataType::Float, InputValues::Int(v)) => ColumnData::Float(
            v.iter()
                .map(|x| exact_int(*x, 1 << 24, "single").map(|x| x as f32))
                .collect::<Result<_>>()?,
        ),
        (DataType::Float, InputValues::Float(v)) => {
            ColumnData::Float(v.iter().map(|x| *x as f32).collect())
        }
        (DataType::Double, InputValues::Int(v)) => ColumnData::Double(
            v.iter()
                .map(|x| exact_int(*x, 1 << 53, "double").map(|x| x as f64))
                .collect::<Result<_>>()?,
        ),
        (DataType::Double, InputValues::Float(v)) => ColumnData::Double(v.clone()),
        (DataType::VarChar | DataType::Geometry, InputValues::Str(v)) => {
            ColumnData::VarChar(v.clone())
        }
        (DataType::Json, InputValues::Json(v)) => ColumnData::Json(v.clone()),
        (DataType::FloatVector, InputValues::FloatVector { dim, values }) => {
            ColumnData::FloatVector {
                dim: *dim,
                values: values.clone().into(),
            }
        }
        // 已经过 `check_sparse`；存规范化后按维度排序的字节，与 3.x `sparse_to_bytes` 相同。函数输出
        // 由写入生成、已按维度排序，3.x 不校验它，原样编码。
        (DataType::SparseFloatVector, InputValues::SparseFloatVector(rows)) => {
            ColumnData::SparseFloatVector(crate::data::SparseData::from_rows(
                rows.iter()
                    .map(|pairs| {
                        if field.is_function_output {
                            Ok(crate::data::sparse::encode(pairs))
                        } else {
                            sparse_value(&field.name, pairs)
                                .map(|v| crate::data::sparse::encode(&v))
                        }
                    })
                    .collect::<Result<Vec<_>>>()?,
            ))
        }
        _ => return Err(mismatch()),
    })
}

/// pyarrow 把整数转成浮点时要求能精确表示（|x| ≤ 2^24 或 2^53），否则报 ArrowInvalid（3.x 中 code 1）。
pub(crate) fn exact_int(x: i64, limit: i64, precision: &str) -> Result<i64> {
    if x.unsigned_abs() > limit.unsigned_abs() {
        return Err(EngineError::invalid(format!(
            "Integer value {x} is outside of the range exactly representable by a IEEE 754 {precision} precision value"
        )));
    }
    Ok(x)
}

fn narrow<T: TryFrom<i64>>(v: &[i64]) -> Option<Vec<T>> {
    v.iter().map(|x| T::try_from(*x).ok()).collect()
}

/// Python `type(value).__name__`。
pub(crate) fn py_type_name(values: &InputValues, row: usize) -> &'static str {
    match values {
        InputValues::Array(rows) => {
            if rows[row].is_some() {
                "list"
            } else {
                "NoneType"
            }
        }
        InputValues::Null(_) => "NoneType",
        InputValues::Nullable { values, validity } => {
            if validity.get(row) {
                py_type_name(values, row)
            } else {
                "NoneType"
            }
        }
        InputValues::JsonValues(v) => match &v[row] {
            Value::Null => "NoneType",
            Value::Bool(_) => "bool",
            Value::String(_) => "str",
            Value::Array(_) => "list",
            Value::Object(_) => "dict",
            Value::Number(n) => {
                if n.as_str().contains(['.', 'e', 'E']) {
                    "float"
                } else {
                    "int"
                }
            }
        },
        InputValues::Bool(_) => "bool",
        InputValues::Int(_) => "int",
        InputValues::Float(_) => "float",
        InputValues::Str(_) => "str",
        InputValues::FloatVector { .. } => "list",
        InputValues::SparseFloatVector(_) => "dict",
        InputValues::Json(v) => match crate::json_text::value(&v[row]) {
            Ok(Value::Object(_)) => "dict",
            Ok(Value::Array(_)) => "list",
            Ok(Value::String(_)) => "str",
            Ok(Value::Bool(_)) => "bool",
            Ok(Value::Number(n)) if n.is_f64() => "float",
            Ok(Value::Number(_)) => "int",
            Ok(Value::Null) => "NoneType",
            // 参照的 JSON 解码失败后保留原文本；存在性探测已把它与 null 区分。
            Err(_) => "str",
        },
    }
}

/// Python `repr(value)`，用于 3.x 的 `value {value!r} does not match dtype` 信息。
pub(crate) fn py_value_repr(values: &InputValues, row: usize) -> String {
    match values {
        InputValues::Array(rows) => match &rows[row] {
            None => "None".into(),
            Some(items) => format!(
                "[{}]",
                (0..items.len())
                    .map(|i| py_value_repr(items, i))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        },
        InputValues::Null(_) => "None".into(),
        InputValues::Nullable { values, validity } => {
            if validity.get(row) {
                py_value_repr(values, row)
            } else {
                "None".into()
            }
        }
        InputValues::JsonValues(v) => py_json_repr(&v[row]),
        InputValues::Bool(v) => if v[row] { "True" } else { "False" }.to_owned(),
        InputValues::Int(v) => v[row].to_string(),
        InputValues::Float(v) => py_float_repr(v[row]),
        InputValues::Str(v) => py_repr(&v[row]),
        InputValues::FloatVector { dim, values } => {
            let items: Vec<String> = values[row * dim..(row + 1) * dim]
                .iter()
                .map(|x| py_float_repr(f64::from(*x)))
                .collect();
            format!("[{}]", items.join(", "))
        }
        InputValues::SparseFloatVector(rows) => {
            let items: Vec<String> = rows[row]
                .iter()
                .map(|&(dim, weight)| format!("{dim}: {}", py_float_repr(f64::from(weight))))
                .collect();
            format!("{{{}}}", items.join(", "))
        }
        InputValues::Json(v) => match crate::json_text::value(&v[row]) {
            Ok(value) => py_json_repr(&value),
            Err(_) => py_repr(&String::from_utf8_lossy(&v[row])),
        },
    }
}

/// 3.x `_validate_sparse_vector`：规范化并要求至少一个非零权重，错误带字段前缀（code 6）。
/// 引擎接口的调用方可能给出重复维度，先按 dict 语义合并，与 gRPC 的解码结果一致。
fn sparse_value(name: &str, pairs: &[(u32, f32)]) -> Result<Vec<(u32, f32)>> {
    let pairs = crate::data::sparse::dict_pairs(pairs.to_vec());
    crate::data::sparse::normalize(&pairs, false).map_err(|message| {
        EngineError::schema(format!("sparse vector field {}: {message}", py_repr(name)))
    })
}

/// 稀疏字段的非空写入值。gRPC 只会给出解码后的 dict；JSON 值来自 json_data，键是字符串。
fn check_sparse(field: &FieldSchema, values: &InputValues, row: usize) -> Result<()> {
    let prefix = |message: String| {
        EngineError::schema(format!(
            "sparse vector field {}: {message}",
            py_repr(&field.name)
        ))
    };
    let object = match values {
        InputValues::SparseFloatVector(rows) => {
            return sparse_value(&field.name, &rows[row]).map(drop);
        }
        InputValues::JsonValues(v) => v[row].as_object().cloned(),
        InputValues::Json(v) => crate::json_text::value(&v[row])
            .ok()
            .and_then(|value| value.as_object().cloned()),
        _ => None,
    };
    match object {
        Some(map) => Err(prefix(match map.keys().next() {
            Some(key) => format!("sparse dimension {} must be int", py_repr(key)),
            None => "sparse vector must contain at least one nonzero float32 weight".to_owned(),
        })),
        None => Err(prefix(format!(
            "sparse vector must be a dict, got {}",
            py_type_name(values, row)
        ))),
    }
}

fn check_loaded(name: &str, state: LoadState, deleted: bool, unusable: bool) -> Result<()> {
    if deleted {
        return Err(EngineError::CollectionNotFound(name.to_owned()));
    }
    if unusable {
        return Err(EngineError::Storage(
            "collection state is unusable after a storage failure".to_owned(),
        ));
    }
    match state {
        LoadState::Loaded => Ok(()),
        LoadState::Released => Err(EngineError::CollectionNotLoaded(name.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 0031：函数输出由写入生成，不经过稀疏值校验，FNV 哈希可以是 2^32-1；普通稀疏字段照常拒绝。
    #[test]
    fn function_outputs_skip_sparse_normalization() {
        let values = InputValues::SparseFloatVector(vec![vec![(5, 1.0), (u32::MAX, 2.0)]]);
        let mut field = FieldSchema::new("sp", DataType::SparseFloatVector);
        assert!(convert_nonnull(&field, &values).is_err());
        field.is_function_output = true;
        let ColumnData::SparseFloatVector(rows) = convert_nonnull(&field, &values).unwrap() else {
            panic!("sparse column lost its type");
        };
        assert_eq!(
            rows.row(0),
            crate::data::sparse::encode(&[(5, 1.0), (u32::MAX, 2.0)])
        );
        assert_eq!(
            crate::data::sparse::output_dim(rows.row(0)).unwrap(),
            1 << 32
        );
    }

    /// 0026：Search + boost 的引擎路径。1 维向量 `[i]`，查询 `[0]`：L2 的内部距离就是 `i`，对外分数是 `i²`。
    mod boosted {
        use super::*;
        use crate::rerank::boost::{BoostFunction, BoostSpec, Mode};
        use crate::timezone::TimezoneSource;

        fn schema(dynamic: bool, extra: Vec<FieldSchema>) -> CollectionSchema {
            let mut fields = vec![
                FieldSchema {
                    is_primary: true,
                    ..FieldSchema::new("id", DataType::Int64)
                },
                FieldSchema {
                    dim: Some(1),
                    ..FieldSchema::new("v", DataType::FloatVector)
                },
                FieldSchema::new("cat", DataType::Int64),
            ];
            fields.extend(extra);
            CollectionSchema {
                functions: Vec::new(),
                fields,
                enable_dynamic_field: dynamic,
                properties: Vec::new(),
            }
        }

        fn loaded(
            schema: CollectionSchema,
            rows: usize,
            extra: Vec<(String, InputValues)>,
        ) -> Collection {
            let mut c = Collection::new("c", schema).unwrap();
            let mut columns = vec![
                (
                    "id".to_owned(),
                    InputValues::Int((0..rows as i64).collect()),
                ),
                (
                    "v".to_owned(),
                    InputValues::FloatVector {
                        dim: 1,
                        values: (0..rows).map(|i| i as f32).collect(),
                    },
                ),
                (
                    "cat".to_owned(),
                    InputValues::Int((0..rows as i64).map(|i| i % 3).collect()),
                ),
            ];
            columns.extend(extra);
            c.insert(InsertBatch {
                num_rows: rows,
                columns,
            })
            .unwrap();
            c.load().unwrap();
            c
        }

        fn weight(weight: f64, filter: Option<&str>) -> BoostFunction {
            BoostFunction {
                weight,
                filter: filter.map(str::to_owned),
                random_score: false,
            }
        }

        fn plan(functions: Vec<BoostFunction>, keep: usize) -> BoostPlan {
            BoostPlan {
                spec: BoostSpec {
                    functions,
                    boost_mode: Mode::Multiply,
                    function_mode: Mode::Multiply,
                },
                keep,
                chained: false,
            }
        }

        struct Call {
            limit: usize,
            offset: usize,
            group: Option<GroupBy>,
            range: Option<SearchRange>,
            output: Vec<String>,
            metric: &'static str,
        }

        impl Default for Call {
            fn default() -> Self {
                Self {
                    limit: 3,
                    offset: 0,
                    group: None,
                    range: None,
                    output: Vec::new(),
                    metric: "L2",
                }
            }
        }

        fn search(c: &Collection, plan: &BoostPlan, call: Call) -> Result<SearchResult> {
            let compute = Compute::new(std::num::NonZeroUsize::MIN).unwrap();
            c.read_snapshot().search_boosted_in(
                SearchRequest {
                    anns_field: None,
                    vectors: QueryVectors::Dense(vec![vec![0.0]]),
                    metric_type: Some(call.metric.to_owned()),
                    limit: call.limit,
                    offset: call.offset,
                    output_fields: call.output,
                    params: Default::default(),
                    negative_top_k: false,
                },
                &compute,
                BoostedFilter {
                    expr: "",
                    range: call.range,
                    group: call.group,
                    timezone: &TimezoneSource::none(),
                },
                plan,
            )
        }

        fn ids(result: &SearchResult) -> Vec<i64> {
            result.hits[0]
                .rows
                .pks
                .iter()
                .map(|pk| match pk {
                    Pk::Int64(i) => *i,
                    Pk::VarChar(_) => panic!("varchar"),
                })
                .collect()
        }

        #[test]
        fn l2_weight_multiplies_the_square_root_and_converts_once() {
            let c = loaded(schema(false, vec![]), 8, vec![]);
            let result = search(
                &c,
                &plan(vec![weight(0.5, Some("id > 1"))], 3),
                Call::default(),
            )
            .unwrap();
            // 内部距离 0, 1, 1(=2·0.5), 1.5(=3·0.5)：平局按 $id。
            assert_eq!(ids(&result), [0, 1, 2]);
            let hits = &result.hits[0];
            assert_eq!(hits.public_scores.as_deref(), Some(&[0.0, 1.0, 1.0][..]));
            assert_eq!(hits.scores, [0.0, 1.0, 1.0]);
            assert!(hits.id_overrides.is_none());
        }

        #[test]
        fn window_is_ten_times_the_end() {
            let c = loaded(schema(false, vec![]), 30, vec![]);
            // 权重 0 把第 19 名（id=19）提到最前：limit=2 的窗口是 20，第 20 名（id=20）不在窗口内。
            let inside = plan(vec![weight(0.0, Some("id == 19"))], 2);
            let call = || Call {
                limit: 2,
                ..Call::default()
            };
            assert_eq!(ids(&search(&c, &inside, call()).unwrap()), [0, 19]);
            let outside = plan(vec![weight(0.0, Some("id == 20"))], 2);
            assert_eq!(ids(&search(&c, &outside, call()).unwrap()), [0, 1]);
            // offset 计入窗口。
            let with_offset = plan(vec![weight(0.0, Some("id == 20"))], 2);
            let result = search(
                &c,
                &with_offset,
                Call {
                    limit: 2,
                    offset: 1,
                    ..Call::default()
                },
            )
            .unwrap();
            assert_eq!(ids(&result), [20, 1]);
        }

        #[test]
        fn keep_is_independent_of_limit_plus_offset() {
            let c = loaded(schema(false, vec![]), 30, vec![]);
            // 负 offset：`limit` 已缩小为 top_k + offset，窗口按它算，返回数仍按 top_k。
            let result = search(
                &c,
                &plan(vec![weight(1.0, None)], 4),
                Call {
                    limit: 3,
                    ..Call::default()
                },
            )
            .unwrap();
            assert_eq!(ids(&result), [0, 1, 2, 3]);
            // 窗口为 0 时没有候选。
            let result = search(
                &c,
                &plan(vec![weight(1.0, None)], 4),
                Call {
                    limit: 0,
                    ..Call::default()
                },
            )
            .unwrap();
            assert!(ids(&result).is_empty());
        }

        #[test]
        fn grouping_happens_after_boost_and_flattened_hits_are_cut_to_keep() {
            let c = loaded(schema(false, vec![]), 30, vec![]);
            let group = |size| GroupBy {
                field: "cat".to_owned(),
                size,
                strict: false,
            };
            // boost 改变分组前的顺序：id=2、5 的距离变成 0，与 id=0 并列，按 $id 排序后 cat=2 成为第二组。
            let boosted = |keep| plan(vec![weight(0.0, Some("id in [2, 5]"))], keep);
            let call = || Call {
                limit: 2,
                group: Some(group(3)),
                ..Call::default()
            };
            let result = search(&c, &boosted(6), call()).unwrap();
            assert_eq!(ids(&result), [0, 3, 6, 2, 5, 8]);
            // 展平后再按 hits[:top_k] 截断（3.x 同）。
            let result = search(&c, &boosted(2), call()).unwrap();
            assert_eq!(ids(&result), [0, 3]);
            assert_eq!(
                result.hits[0].group_values,
                Some(ColumnData::Int64(vec![0, 0]))
            );
            // offset 为正时切展平后的命中。
            let result = search(
                &c,
                &plan(vec![weight(1.0, None)], 2),
                Call {
                    limit: 2,
                    offset: 1,
                    group: Some(group(2)),
                    ..Call::default()
                },
            )
            .unwrap();
            assert_eq!(ids(&result), [3, 1]);
            // 负 group_size：每组留不下命中。
            let result = search(
                &c,
                &plan(vec![weight(1.0, None)], 2),
                Call {
                    limit: 2,
                    group: Some(group(-1)),
                    ..Call::default()
                },
            )
            .unwrap();
            assert!(ids(&result).is_empty());
        }

        #[test]
        fn same_named_fields_override_then_get_stripped() {
            let extra = vec![
                FieldSchema::new("$distance", DataType::Int64),
                FieldSchema::new("$id", DataType::Int64),
            ];
            let c = loaded(
                schema(false, extra),
                4,
                vec![
                    (
                        "$distance".to_owned(),
                        InputValues::Int(vec![30, 20, 10, 40]),
                    ),
                    ("$id".to_owned(), InputValues::Int(vec![100, 100, 200, 300])),
                ],
            );
            let result = search(
                &c,
                &plan(vec![weight(2.0, Some("id == 3"))], 4),
                Call {
                    limit: 4,
                    output: vec!["$distance".to_owned(), "cat".to_owned()],
                    ..Call::default()
                },
            )
            .unwrap();
            let hits = &result.hits[0];
            // 距离来自同名字段；过滤里的主键同样是盖掉后的值，`id == 3` 不命中。
            assert_eq!(ids(&result), [2, 1, 0, 3]);
            assert_eq!(
                hits.public_scores.as_deref(),
                Some(&[100.0, 400.0, 900.0, 1600.0][..])
            );
            assert_eq!(
                hits.id_overrides,
                Some(vec![
                    PyVal::Int(200),
                    PyVal::Int(100),
                    PyVal::Int(100),
                    PyVal::Int(300)
                ])
            );
            // 输出里同名字段是空值占位，其余字段不受影响。
            let distance = &hits
                .rows
                .fields
                .iter()
                .find(|(n, _)| n == "$distance")
                .unwrap()
                .1;
            assert!((0..4).all(|row| distance.is_null(row)));
            let cat = &hits.rows.fields.iter().find(|(n, _)| n == "cat").unwrap().1;
            assert!(!cat.is_null(0));
        }

        #[test]
        fn engine_group_on_stripped_fields_is_one_null_group() {
            let c = loaded(
                schema(false, vec![FieldSchema::new("$id", DataType::Int64)]),
                4,
                vec![("$id".to_owned(), InputValues::Int(vec![7, 8, 9, 10]))],
            );
            let result = search(
                &c,
                &plan(vec![weight(1.0, None)], 4),
                Call {
                    limit: 4,
                    group: Some(GroupBy {
                        field: "$id".to_owned(),
                        size: 1,
                        strict: false,
                    }),
                    ..Call::default()
                },
            )
            .unwrap();
            let hits = &result.hits[0];
            assert_eq!(hits.id_overrides, Some(vec![PyVal::Int(7)]));
            let values = hits.group_values.as_ref().unwrap();
            assert_eq!(values.len(), 1);
            assert!(values.is_null(0));
        }

        #[test]
        fn dynamic_keys_override_only_inside_the_projection() {
            let c = loaded(
                schema(true, vec![]),
                3,
                vec![(
                    META_FIELD.to_owned(),
                    InputValues::Json(vec![
                        br#"{"$distance":5,"x":1}"#.to_vec(),
                        br#"{"$distance":1,"x":2}"#.to_vec(),
                        br#"{"$distance":3,"x":3}"#.to_vec(),
                    ]),
                )],
            );
            let boost = plan(vec![weight(1.0, Some("dyn_key > 0"))], 3);
            // 默认投影含全部动态键：距离被盖掉，输出时键被剥掉。
            let result = search(
                &c,
                &boost,
                Call {
                    metric: "IP",
                    ..Call::default()
                },
            )
            .unwrap();
            assert_eq!(ids(&result), [1, 2, 0]);
            assert_eq!(
                result.hits[0].public_scores.as_deref(),
                Some(&[-1.0, -3.0, -5.0][..])
            );
            let meta = result.hits[0].rows.meta.as_ref().unwrap();
            assert!(meta.iter().all(|m| !m.contains_key("$distance")));
            assert!(meta.iter().all(|m| m.contains_key("x")));
            // 投影外的动态键不覆盖。
            let result = search(
                &c,
                &boost,
                Call {
                    metric: "L2",
                    output: vec!["cat".to_owned()],
                    ..Call::default()
                },
            )
            .unwrap();
            assert_eq!(ids(&result), [0, 1, 2]);
            assert_eq!(
                result.hits[0].public_scores.as_deref(),
                Some(&[0.0, 1.0, 4.0][..])
            );
        }

        #[test]
        fn filter_errors_are_reported_even_without_candidates() {
            let c = loaded(schema(false, vec![]), 3, vec![]);
            let boost = plan(vec![weight(1.0, Some("nosuch > 1"))], 0);
            let error = search(
                &c,
                &boost,
                Call {
                    limit: 0,
                    ..Call::default()
                },
            )
            .unwrap_err();
            assert!(
                matches!(&error, EngineError::SchemaValidation(m) if m.contains("unknown field 'nosuch'")),
                "{error}"
            );
            // 空结果时 random_score 用不到，不报 UNIMPLEMENTED。
            let mut random = weight(1.0, None);
            random.random_score = true;
            let empty = search(
                &c,
                &plan(vec![random.clone()], 0),
                Call {
                    limit: 0,
                    ..Call::default()
                },
            )
            .unwrap();
            assert!(ids(&empty).is_empty());
            // 过滤不命中时同样用不到；命中才报。
            random.filter = Some("id > 100".to_owned());
            assert!(search(&c, &plan(vec![random.clone()], 3), Call::default()).is_ok());
            random.filter = Some("id == 1".to_owned());
            assert!(matches!(
                search(&c, &plan(vec![random], 3), Call::default()),
                Err(EngineError::Unsupported { .. })
            ));
        }

        #[test]
        fn range_filter_keeps_the_boost_window() {
            let c = loaded(schema(false, vec![]), 30, vec![]);
            // 范围内 id <= 12；3.x 按窗口（limit=2 时 20）而不是 limit 截断范围结果。
            let result = search(
                &c,
                &plan(vec![weight(0.0, Some("id == 12"))], 2),
                Call {
                    limit: 2,
                    range: Some(SearchRange {
                        radius: Some(150.0),
                        range_filter: None,
                    }),
                    ..Call::default()
                },
            )
            .unwrap();
            assert_eq!(ids(&result), [0, 12]);
        }

        #[test]
        fn plain_search_does_not_report_rerank_fields() {
            let c = loaded(schema(false, vec![]), 3, vec![]);
            let compute = Compute::new(std::num::NonZeroUsize::MIN).unwrap();
            let result = c
                .read_snapshot()
                .search(
                    SearchRequest {
                        anns_field: None,
                        vectors: QueryVectors::Dense(vec![vec![0.0]]),
                        metric_type: Some("L2".to_owned()),
                        limit: 2,
                        offset: 0,
                        output_fields: Vec::new(),
                        params: Default::default(),
                        negative_top_k: false,
                    },
                    &compute,
                )
                .unwrap();
            assert!(result.hits[0].public_scores.is_none());
            assert!(result.hits[0].id_overrides.is_none());
        }
    }

    #[test]
    fn creation_reads_the_database_zone_once_for_validation_and_normalization() {
        let mut id = FieldSchema::new("id", DataType::Int64);
        id.is_primary = true;
        let mut vector = FieldSchema::new("v", DataType::FloatVector);
        vector.dim = Some(2);
        let mut ts = FieldSchema::new("ts", DataType::Timestamptz);
        ts.nullable = true;
        ts.default_value = Some(serde_json::json!("2025-07-01T12:00:00"));
        let schema = CollectionSchema {
            functions: Vec::new(),
            fields: vec![id, vector, ts],
            enable_dynamic_field: false,
            properties: Vec::new(),
        };
        let reads = std::cell::Cell::new(0);
        // 每次读取返回不同的时区：校验与归一化若各读一次，会看到并发改动前后的两个值。
        let database = || {
            reads.set(reads.get() + 1);
            Ok(Some(
                if reads.get() == 1 {
                    "UTC"
                } else {
                    "Asia/Shanghai"
                }
                .to_owned(),
            ))
        };
        let collection = Collection::new_in("c", schema, &database).unwrap();
        assert_eq!(reads.get(), 1);
        assert_eq!(
            collection.schema().fields[2].default_value,
            Some(serde_json::json!(1_751_371_200_000_000_i64))
        );
    }

    #[test]
    fn persistent_json_default_keeps_normalized_wal_bytes() {
        use crate::{Compute, DataDir, Db};
        for key in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let db = Db::new(
                DataDir::open(root.path()).unwrap(),
                Compute::new(std::num::NonZeroUsize::MIN).unwrap(),
            )
            .unwrap();
            db.create_collection(
                "",
                "c",
                CollectionSchema {
                    fields: vec![
                        FieldSchema {
                            is_primary: true,
                            ..FieldSchema::new("id", DataType::Int64)
                        },
                        FieldSchema {
                            is_partition_key: key,
                            ..FieldSchema::new("k", DataType::Int64)
                        },
                        FieldSchema {
                            dim: Some(2),
                            ..FieldSchema::new("v", DataType::FloatVector)
                        },
                        FieldSchema {
                            default_value: Some(
                                crate::json_text::value_str(r#"{"z":1E2,"a":"中文"}"#).unwrap(),
                            ),
                            ..FieldSchema::new("j", DataType::Json)
                        },
                    ],
                    ..Default::default()
                },
            )
            .unwrap();
            crate::storage::arrow_data::take_json_encoding_count();
            db.insert(
                "",
                "c",
                InsertBatch {
                    num_rows: 2,
                    columns: vec![
                        ("id".into(), InputValues::Int(vec![1, 2])),
                        ("k".into(), InputValues::Int(vec![0, 1])),
                        (
                            "v".into(),
                            InputValues::FloatVector {
                                dim: 2,
                                values: vec![1.; 4],
                            },
                        ),
                    ],
                },
            )
            .unwrap();
            assert_eq!(crate::storage::arrow_data::take_json_encoding_count(), 2);
            let wal = crate::storage::wal::read_prefix(
                &root.path().join("collections/c/wal/wal_data_000001.arrow"),
            )
            .unwrap();
            assert_eq!(
                wal.batches
                    .iter()
                    .map(arrow_array::RecordBatch::num_rows)
                    .sum::<usize>(),
                2
            );
            for batch in wal.batches {
                let column = batch
                    .column(5)
                    .as_any()
                    .downcast_ref::<arrow_array::StringArray>()
                    .unwrap();
                for row in 0..batch.num_rows() {
                    assert_eq!(
                        column.value(row).as_bytes(),
                        r#"{"z": 100.0, "a": "中文"}"#.as_bytes()
                    );
                }
            }
            db.close();
        }
    }

    #[test]
    fn persistent_json_write_normalizes_once_for_insert_and_upsert_in_every_bucket() {
        use crate::storage::arrow_data::take_json_encoding_count;
        use crate::{Compute, DataDir, Db};
        for key in [false, true] {
            for nullable in [false, true] {
                let root = tempfile::tempdir().unwrap();
                let db = Db::new(
                    DataDir::open(root.path()).unwrap(),
                    Compute::new(std::num::NonZeroUsize::MIN).unwrap(),
                )
                .unwrap();
                let schema = CollectionSchema {
                    fields: vec![
                        FieldSchema {
                            is_primary: true,
                            ..FieldSchema::new("id", DataType::Int64)
                        },
                        FieldSchema {
                            is_partition_key: key,
                            ..FieldSchema::new("k", DataType::Int64)
                        },
                        FieldSchema {
                            dim: Some(2),
                            ..FieldSchema::new("v", DataType::FloatVector)
                        },
                        FieldSchema {
                            nullable,
                            ..FieldSchema::new("j", DataType::Json)
                        },
                    ],
                    ..Default::default()
                };
                db.create_collection("", "c", schema).unwrap();
                let mut json = InputValues::Json(vec![
                    br#" {"z":1E2,"a":2} "#.to_vec(),
                    br#"{"k":[1,2.5]}"#.to_vec(),
                    br#"{"last":true}"#.to_vec(),
                ]);
                if nullable {
                    json = InputValues::Nullable {
                        values: Box::new(json),
                        validity: crate::data::Validity::from_bools(&[true, false, true]),
                    };
                }
                let batch = InsertBatch {
                    num_rows: 3,
                    columns: vec![
                        ("id".into(), InputValues::Int(vec![1, 2, 1])),
                        ("k".into(), InputValues::Int(vec![0, 1, 11])),
                        (
                            "v".into(),
                            InputValues::FloatVector {
                                dim: 2,
                                values: vec![1.; 6],
                            },
                        ),
                        ("j".into(), json),
                    ],
                };
                take_json_encoding_count();
                db.insert("", "c", batch.clone()).unwrap();
                assert_eq!(
                    take_json_encoding_count(),
                    3,
                    "insert key={key} nullable={nullable}"
                );
                db.upsert_with_pk_type("", "c", batch.clone()).unwrap();
                assert_eq!(
                    take_json_encoding_count(),
                    3,
                    "upsert key={key} nullable={nullable}"
                );
                let handle = db.collection("", "c").unwrap();
                let next_seq = handle.read().next_seq;
                let wal_dir = root.path().join("collections/c/wal");
                let files = || {
                    std::fs::read_dir(&wal_dir)
                        .unwrap()
                        .map(|entry| {
                            let path = entry.unwrap().path();
                            (
                                path.file_name().unwrap().to_owned(),
                                std::fs::read(path).unwrap(),
                            )
                        })
                        .collect::<std::collections::BTreeMap<_, _>>()
                };
                let before = files();
                let mut bad = batch;
                bad.columns[3].1 = InputValues::Json(vec![
                    b"{}".to_vec(),
                    br#"{"bad":1e999}"#.to_vec(),
                    b"{}".to_vec(),
                ]);
                assert!(db.insert("", "c", bad.clone()).is_err());
                assert_eq!(handle.read().next_seq, next_seq);
                assert_eq!(files(), before);
                assert!(db.upsert_with_pk_type("", "c", bad).is_err());
                assert_eq!(handle.read().next_seq, next_seq);
                assert_eq!(files(), before);
                db.close();
            }
        }
    }

    #[test]
    fn selected_visibility_reuses_columns_and_old_vector_snapshot_after_mask_update() {
        use crate::storage::visibility::partitions::{
            PartitionRow, PartitionVisibility, SourceKind,
        };
        use crate::storage::visibility::{RowLocation, SourceId};
        let mut id = FieldSchema::new("id", DataType::Int64);
        id.is_primary = true;
        let mut vector = FieldSchema::new("v", DataType::FloatVector);
        vector.dim = Some(2);
        let mut collection = Collection::new(
            "c",
            CollectionSchema {
                functions: Vec::new(),
                fields: vec![id, vector],
                enable_dynamic_field: false,
                properties: vec![],
            },
        )
        .unwrap();
        collection
            .insert(InsertBatch {
                num_rows: 2,
                columns: vec![
                    ("id".into(), InputValues::Int(vec![1, 2])),
                    (
                        "v".into(),
                        InputValues::FloatVector {
                            dim: 2,
                            values: vec![1., 0., 2., 0.],
                        },
                    ),
                ],
            })
            .unwrap();
        let mut visibility = PartitionVisibility::default();
        visibility
            .register_source(SourceId(1), 2, SourceKind::Active)
            .unwrap();
        for row in 0..2 {
            visibility
                .insert(
                    Pk::Int64(row + 1),
                    PartitionRow {
                        partition: row as u32,
                        location: RowLocation {
                            source: SourceId(1),
                            row: row as usize,
                            seq: row as u64 + 1,
                        },
                    },
                )
                .unwrap();
        }
        let snapshot = collection
            .read_snapshot_with_visibility(&visibility.snapshot(Some(&[0])))
            .unwrap();
        assert!(Arc::ptr_eq(
            &snapshot.chunks[0].data,
            &collection.chunks.values().next().unwrap().data
        ));
        visibility.committed_delete(Pk::Int64(1), 3).unwrap();
        assert_eq!(
            snapshot
                .query("", &["v".into()], None, 0)
                .unwrap()
                .rows
                .fields[0]
                .1,
            ColumnData::FloatVector {
                dim: 2,
                values: vec![1., 0.].into()
            }
        );
        assert_eq!(
            collection
                .read_snapshot_with_visibility(&visibility.snapshot(Some(&[0])))
                .unwrap()
                .count_filtered("")
                .unwrap(),
            0
        );
        let mut wrong = PartitionVisibility::default();
        wrong
            .register_source(SourceId(1), 1, SourceKind::Active)
            .unwrap();
        assert!(
            collection
                .read_snapshot_with_visibility(&wrong.snapshot(None))
                .is_err()
        );
        assert_eq!(collection.count(), 2);
    }

    #[test]
    fn descending_key_orders_negative_scores() {
        let values = [f64::INFINITY, 3.5, 1.0, 0.0, -0.5, -2.0, f64::NEG_INFINITY];
        let keys: Vec<u64> = values.iter().map(|v| descending_key(*v)).collect();
        assert!(keys.windows(2).all(|w| w[0] < w[1]), "{keys:?}");
    }

    /// BM25 的对外距离是负数，range 按 L2 一侧比较（3.x `_apply_range_filter` 的 else 分支，不平方）：
    /// `radius=-0.3, range_filter=-3` 命中 -1，反过来写一条都不命中。
    #[test]
    fn bm25_range_compares_negative_distances_like_l2() {
        let range = |radius, range_filter| SearchRange {
            radius: Some(radius),
            range_filter: Some(range_filter),
        };
        assert!(range(-0.3, -3.0).contains(Metric::Bm25, -1.0));
        assert!(range(-0.3, -3.0).contains(Metric::Bm25, -3.0));
        // 边界值取 float32 能精确表示的数：`d < radius` 是开区间。
        assert!(!range(-0.5, -3.0).contains(Metric::Bm25, -0.5));
        assert!(!range(-3.0, -0.3).contains(Metric::Bm25, -1.0));
        assert!(!Metric::Bm25.higher_is_better());
        assert_eq!(Metric::Bm25.public_f64(-1.5), -1.5);
        assert_eq!(Metric::Bm25.internal(-1.5), -1.5);
        assert_eq!(Metric::Bm25.public_from_internal(-1.5), -1.5);
    }

    #[test]
    fn active_range_rejects_nan_scores_and_nan_bounds() {
        for metric in [Metric::L2, Metric::Ip, Metric::Cosine, Metric::Bm25] {
            for range in [
                SearchRange {
                    radius: Some(10.),
                    range_filter: None,
                },
                SearchRange {
                    radius: None,
                    range_filter: Some(10.),
                },
            ] {
                assert!(!range.contains(metric, f32::NAN));
            }
            assert!(
                !SearchRange {
                    radius: Some(f64::NAN),
                    range_filter: None
                }
                .contains(metric, 1.)
            );
            assert!(
                !SearchRange {
                    radius: None,
                    range_filter: Some(f64::NAN)
                }
                .contains(metric, 1.)
            );
        }
    }

    #[test]
    fn json_null_probe_matches_parser_and_rejects_non_json_whitespace() {
        let check = |text: &[u8]| {
            let expected = crate::json_text::value(text).is_ok_and(|value| value.is_null());
            assert_eq!(json_text_is_null(text), expected, "{text:?}");
        };
        // 覆盖全部字节边界，防止 trim_ascii 扩大 JSON 空白集合或 UTF-8 解码改变语义。
        for prefix in 0..=u8::MAX {
            for suffix in 0..=u8::MAX {
                check(&[prefix, b'n', b'u', b'l', b'l', suffix]);
            }
        }
        for text in [
            &b"null"[..],
            b" \t\n\rnull\r\n\t ",
            b"",
            b" \t\r\n",
            b"n ull",
            b"nu\nll",
            b"null null",
            b"null0",
            b"\x0cnull",
            b"null\x0b",
            b"\xef\xbb\xbfnull",
            b"\xc2\xa0null",
            b"null\0",
            b"\"null\"",
            b"[null]",
            b"{\"x\":null}",
            b"false",
            b"0",
            b"{}",
            b"[]",
            b"NULL",
            b"nul",
            b"null\xff",
        ] {
            check(text);
        }
    }

    #[test]
    fn zero_row_source_skips_sidecar_metadata() {
        use crate::{DataDir, Db};
        let root = tempfile::tempdir().unwrap();
        let mut id = FieldSchema::new("id", DataType::Int64);
        id.is_primary = true;
        let mut v = FieldSchema::new("v", DataType::FloatVector);
        v.dim = Some(2);
        let db = Db::new(
            DataDir::open(root.path()).unwrap(),
            Compute::for_host().unwrap(),
        )
        .unwrap();
        db.create_collection(
            "",
            "c",
            CollectionSchema {
                functions: Vec::new(),
                fields: vec![id, v],
                enable_dynamic_field: false,
                properties: vec![],
            },
        )
        .unwrap();
        let handle = db.collection("", "c").unwrap();
        {
            let mut c = handle.write();
            c.indexes.push(IndexSpec {
                field_name: "v".into(),
                index_type: "HNSW".into(),
                metric_type: "NONE".into(),
                params: Map::new(),
                search_params: Map::new(),
            });
            c.release();
            let p = c.persistent_mut().unwrap();
            // 零行数据文件在恢复入口已拒绝；直接验证 load 原语对零行来源的跳过边界。
            p.data_sources.insert(
                ("_default".into(), "data/zero.parquet".into()),
                p.active.source,
            );
            let parent = p.dir.join("partitions/_default");
            std::fs::create_dir_all(&parent).unwrap();
            std::fs::write(parent.join("indexes"), b"stat would fail").unwrap();
            c.load().unwrap();
            assert_eq!(c.load_state(), LoadState::Loaded);
        }
        db.close();
    }

    #[test]
    fn recovered_segments_move_buffers_into_read_blocks_while_wal_keeps_its_batch() {
        use crate::storage::recovery::load_committed;
        use crate::{DataDir, Db};
        let root = tempfile::tempdir().unwrap();
        let mut id = FieldSchema::new("id", DataType::Int64);
        id.is_primary = true;
        let mut vector = FieldSchema::new("v", DataType::FloatVector);
        vector.dim = Some(2);
        let mut tag = FieldSchema::new("tag", DataType::VarChar);
        tag.max_length = Some(100);
        let schema = CollectionSchema {
            functions: Vec::new(),
            fields: vec![id, vector, tag, FieldSchema::new("json", DataType::Json)],
            enable_dynamic_field: true,
            properties: vec![],
        };
        let db = Db::new(
            DataDir::open(root.path()).unwrap(),
            Compute::for_host().unwrap(),
        )
        .unwrap();
        db.create_collection("", "c", schema).unwrap();
        for ids in [vec![1, 2], vec![3, 4]] {
            db.insert(
                "",
                "c",
                InsertBatch {
                    num_rows: 2,
                    columns: vec![
                        ("id".into(), InputValues::Int(ids)),
                        (
                            "v".into(),
                            InputValues::FloatVector {
                                dim: 2,
                                values: vec![1.0, 0.0, 2.0, 0.0],
                            },
                        ),
                        (
                            "tag".into(),
                            InputValues::Str(vec!["中文".into(), "é".into()]),
                        ),
                        (
                            "json".into(),
                            InputValues::Json(vec![br#"{"wide":9007199254740993}"#.to_vec(); 2]),
                        ),
                        (
                            "$meta".into(),
                            InputValues::Json(vec![br#"{"x":"dynamic"}"#.to_vec(); 2]),
                        ),
                    ],
                },
            )
            .unwrap();
            db.flush_collection("", "c").unwrap();
        }
        db.close();
        let dir = root.path().join("collections/c");
        let mut recovered = load_committed(&dir).unwrap();
        fn addresses(
            columns: &[ColumnData],
            seqs: &[u64],
            meta: &Option<Vec<Map<String, Value>>>,
        ) -> [usize; 5] {
            let ColumnData::FloatVector { values, .. } = &columns[1] else {
                panic!("vector")
            };
            let ColumnData::VarChar(tags) = &columns[2] else {
                panic!("tag")
            };
            let ColumnData::Json(json) = &columns[3] else {
                panic!("json")
            };
            [
                values.as_ptr() as usize,
                tags[0].as_ptr() as usize,
                json[0].as_ptr() as usize,
                seqs.as_ptr() as usize,
                meta.as_ref().unwrap().as_ptr() as usize,
            ]
        }
        let original = recovered
            .segments
            .iter()
            .flat_map(|s| &s.batches)
            .map(|b| addresses(&b.columns, &b.seqs, &b.meta))
            .collect::<Vec<_>>();
        assert_eq!(original.len(), 2);
        let mut wal = recovered.segments[0].batches[0].clone();
        wal.seqs = vec![5, 6];
        wal.columns[0] = ColumnData::Int64(vec![5, 6]);
        recovered
            .active_memtable
            .apply_data(&recovered.schema, wal, &mut recovered.visibility)
            .unwrap();
        recovered.next_seq = 7;
        let active = Arc::clone(&recovered.active_memtable.read_batches()[0]);
        let active_addresses = addresses(&active.columns, &active.seqs, &active.meta);
        let c = Collection::from_recovered("c", recovered, dir).unwrap();
        for (chunk, expected) in c
            .chunks
            .values()
            .filter(|c| c.generation == 0)
            .zip(&original)
        {
            assert_eq!(
                addresses(&chunk.columns, &chunk.seqs, &chunk.meta),
                *expected
            );
            assert_eq!(
                chunk.norms,
                FloatBuf::from(vec![flat::norm(&[1.0, 0.0]), flat::norm(&[2.0, 0.0])])
            );
        }
        assert_eq!(
            c.chunks.values().filter(|c| c.generation == 0).count(),
            original.len()
        );
        let retained = &c.persistent().unwrap().active.read_batches()[0];
        assert!(Arc::ptr_eq(&active, retained));
        assert_eq!(
            addresses(&retained.columns, &retained.seqs, &retained.meta),
            active_addresses
        );
        // 活跃 WAL 的块直接共享 memtable 的不可变 Arc<DecodedData>（0051）。
        let wal_chunk = c.chunks.values().find(|c| c.generation != 0).unwrap();
        assert!(Arc::ptr_eq(&wal_chunk.decoded, retained));
        let wal_addresses = addresses(&wal_chunk.columns, &wal_chunk.seqs, &wal_chunk.meta);
        assert_eq!(wal_addresses, active_addresses);
        assert_eq!(c.count(), 6);
        assert_eq!(
            c.get(&[Pk::Int64(1), Pk::Int64(5)], &["tag".into()])
                .unwrap()
                .rows
                .pks,
            vec![Pk::Int64(1), Pk::Int64(5)]
        );
    }

    #[test]
    fn recovery_requires_a_position_for_live_rows_but_allows_dead_row_placeholders() {
        use crate::storage::recovery::load_committed;
        use crate::{DataDir, Db};
        for force_live in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let mut rng = Rng(3);
            let db = Db::new(
                DataDir::open(root.path()).unwrap(),
                Compute::for_host().unwrap(),
            )
            .unwrap();
            db.create_collection("", "c", collection(&mut rng, 2).schema.clone())
                .unwrap();
            db.close();
            let dir = root.path().join("collections/c");
            let mut recovered = load_committed(&dir).unwrap();
            let source = recovered.active_memtable.source;
            recovered.visibility.apply_delete(Pk::Int64(1), 5).unwrap();
            recovered
                .active_memtable
                .apply_data(
                    &recovered.schema,
                    DecodedData {
                        seqs: vec![1],
                        columns: vec![
                            ColumnData::Int64(vec![1]),
                            ColumnData::FloatVector {
                                dim: 2,
                                values: vec![1.0, 0.0].into(),
                            },
                        ],
                        meta: None,
                    },
                    &mut recovered.visibility,
                )
                .unwrap();
            // 构造不一致的恢复对象：位图声称有效，但 memtable 未保留这行的位次。
            if force_live {
                recovered
                    .visibility
                    .apply_row(Pk::Int64(1), 6, source, 0)
                    .unwrap();
            }
            let result = Collection::from_recovered("c", recovered, dir);
            if force_live {
                assert!(
                    matches!(result, Err(EngineError::Storage(message)) if message.contains("has no memtable position"))
                );
            } else {
                assert_eq!(result.unwrap().count(), 0);
            }
        }
    }

    #[cfg(feature = "fault-injection")]
    #[test]
    fn publication_poison_after_committed_manifest_recovers_without_replaying_retained_wal() {
        use crate::storage::{fs_commit, runtime};
        use crate::{DataDir, Db};
        let root = tempfile::tempdir().unwrap();
        let mut rng = Rng(9);
        let db = Db::new(
            DataDir::open(root.path()).unwrap(),
            Compute::for_host().unwrap(),
        )
        .unwrap();
        db.create_collection("", "c", collection(&mut rng, 2).schema.clone())
            .unwrap();
        db.insert(
            "",
            "c",
            InsertBatch {
                num_rows: 2,
                columns: vec![
                    ("id".into(), InputValues::Int(vec![1, 2])),
                    (
                        "v".into(),
                        InputValues::FloatVector {
                            dim: 2,
                            values: vec![1.0, 0.0, 2.0, 0.0],
                        },
                    ),
                ],
            },
        )
        .unwrap();
        let handle = db.collection("", "c").unwrap();
        let mut c = handle.write();
        c.persistent_mut().unwrap().freeze_active(false).unwrap();
        let persistent = c.persistent().unwrap();
        let work = persistent.front().unwrap();
        let dir = persistent.dir.clone();
        let manifest = persistent.manifest.clone();
        let schema = c.schema().clone();
        drop(c);
        fs_commit::inject_manifest_dir_sync_failure_once();
        let outcome = runtime::flush_one(&dir, &manifest, &work, &schema, true).unwrap();
        assert!(matches!(
            outcome.post_commit_error,
            Some(runtime::PostCommitError::Durability(_))
        ));
        assert_eq!(std::fs::read_dir(dir.join("wal")).unwrap().count(), 1);
        let mut mapping = outcome.mapping;
        mapping[0] = None;
        assert!(
            handle
                .write()
                .publish_generation(&work, outcome.manifest, &mapping, outcome.pieces, true)
                .is_err()
        );
        assert!(matches!(
            db.collection("", "c"),
            Err(EngineError::Storage(_))
        ));
        db.close();
        let reopened = Db::new(
            DataDir::open(root.path()).unwrap(),
            Compute::for_host().unwrap(),
        )
        .unwrap();
        let recovered = reopened.collection("", "c").unwrap();
        assert_storage_mapping(&recovered.read());
        assert_eq!(recovered.read().count(), 2);
        assert_eq!(
            recovered
                .read()
                .get(&[Pk::Int64(1), Pk::Int64(2)], &[])
                .unwrap()
                .rows
                .pks,
            [Pk::Int64(1), Pk::Int64(2)]
        );
        reopened.close();
    }

    #[test]
    fn committed_ties_use_source_rank_then_original_parquet_row() {
        use crate::{DataDir, Db};
        let root = tempfile::tempdir().unwrap();
        let mut rng = Rng(6);
        let db = Db::new(
            DataDir::open(root.path()).unwrap(),
            Compute::for_host().unwrap(),
        )
        .unwrap();
        db.create_collection("", "c", collection(&mut rng, 2).schema.clone())
            .unwrap();
        let rows = |ids: &[i64]| InsertBatch {
            num_rows: ids.len(),
            columns: vec![
                ("id".into(), InputValues::Int(ids.to_vec())),
                (
                    "v".into(),
                    InputValues::FloatVector {
                        dim: 2,
                        values: [1.0, 0.0].repeat(ids.len()),
                    },
                ),
            ],
        };
        db.insert("", "c", rows(&[1, 2, 3])).unwrap();
        db.flush_collection("", "c").unwrap();
        db.delete("", "c", &[Pk::Int64(1), Pk::Int64(2)]).unwrap();
        db.insert("", "c", rows(&[4, 5])).unwrap();
        db.flush_collection("", "c").unwrap();
        let handle = db.collection("", "c").unwrap();
        let c = handle.read();
        assert_storage_mapping(&c);
        let first = c.chunks.first_key_value().unwrap().1;
        assert_eq!(first.live.len, 3);
        assert_eq!(
            (first.live.get(0), first.live.get(1), first.live.get(2)),
            (false, false, true)
        );
        let req = SearchRequest {
            anns_field: None,
            vectors: QueryVectors::Dense(vec![vec![1.0, 0.0]]),
            metric_type: Some("L2".into()),
            limit: 10,
            offset: 0,
            output_fields: vec![],
            params: Default::default(),
            negative_top_k: false,
        };
        assert_eq!(
            c.search(req, db.compute()).unwrap().hits[0].rows.pks,
            [Pk::Int64(3), Pk::Int64(4), Pk::Int64(5)]
        );
        drop(c);
        db.close();
    }

    fn assert_storage_mapping(c: &Collection) {
        let persistent = c.persistent().unwrap();
        let visibility = persistent.visibility.snapshot();
        let mut physical_rows = HashMap::<SourceId, usize>::new();
        let mut live_count = 0;
        for (&id, chunk) in &c.chunks {
            let cursor = physical_rows.entry(chunk.source).or_default();
            assert_eq!(chunk.row_start, *cursor);
            *cursor += chunk.live.len;
            assert_eq!(chunk.seqs.len(), chunk.live.len);
            assert_eq!(chunk.orders.len(), chunk.live.len);
            for row in 0..chunk.live.len {
                assert_eq!(
                    visibility.is_live(chunk.source, chunk.row_start + row),
                    Some(chunk.live.get(row))
                );
                if chunk.live.get(row) {
                    live_count += 1;
                    let pk = pk_at(&chunk.columns[c.pk_pos], row);
                    let at = *c.pk_index.get(&pk).unwrap();
                    assert_eq!((at.chunk, at.row), (id, row));
                    let stored = persistent.visibility.latest_data(&pk).unwrap();
                    assert_eq!(
                        (stored.source, stored.row, stored.seq),
                        (chunk.source, chunk.row_start + row, chunk.seqs[row])
                    );
                }
            }
        }
        assert_eq!(live_count, c.count());
        assert_eq!(live_count, visibility.live_count);
        let committed_sources = c
            .chunks
            .values()
            .filter(|c| c.generation == 0)
            .map(|c| c.source)
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(
            committed_sources.len(),
            persistent.manifest.partitions["_default"].data_files.len()
        );
    }

    #[test]
    fn row_model_matches_blocks_primary_references_and_storage_after_each_publication() {
        use crate::{DataDir, Db};
        let root = tempfile::tempdir().unwrap();
        let mut rng = Rng(19);
        let template = collection(&mut rng, 2);
        let db = Db::new(
            DataDir::open(root.path()).unwrap(),
            Compute::for_host().unwrap(),
        )
        .unwrap();
        db.create_collection("", "c", template.schema.clone())
            .unwrap();
        let handle = db.collection("", "c").unwrap();
        let mut model = HashMap::new();
        let mut previous_snapshots = Vec::new();
        let req = SearchRequest {
            anns_field: None,
            vectors: QueryVectors::Dense(vec![vec![0.0, 0.0]]),
            metric_type: Some("L2".into()),
            limit: 100,
            offset: 0,
            output_fields: vec!["*".into()],
            params: Default::default(),
            negative_top_k: false,
        };
        for step in 0..180 {
            let pk = rng.below(13) as i64;
            if step % 7 == 0 {
                db.delete("", "c", &[Pk::Int64(pk)]).unwrap();
                model.remove(&pk);
            } else {
                let value = step as f32;
                let batch = InsertBatch {
                    num_rows: 1,
                    columns: vec![
                        ("id".into(), InputValues::Int(vec![pk])),
                        (
                            "v".into(),
                            InputValues::FloatVector {
                                dim: 2,
                                values: vec![value, 0.0],
                            },
                        ),
                    ],
                };
                if step % 3 == 0 {
                    db.upsert_with_pk_type("", "c", batch).unwrap();
                } else {
                    db.insert("", "c", batch).unwrap();
                }
                model.insert(pk, value);
            }
            if step % 11 == 0 {
                let snapshot = handle.read().read_snapshot();
                let expected = snapshot.search(req.clone(), db.compute()).unwrap();
                previous_snapshots.push((snapshot, expected));
                db.flush_collection("", "c").unwrap();
            }
            let c = handle.read();
            assert_storage_mapping(&c);
            assert_eq!(c.count(), model.len());
            let mut ids: Vec<_> = model.keys().copied().collect();
            ids.sort();
            let pks: Vec<_> = ids.iter().map(|id| Pk::Int64(*id)).collect();
            let actual = c.get(&pks, &["v".into()]).unwrap();
            assert_eq!(actual.rows.pks, pks);
            assert_eq!(
                actual.rows.fields[0].1,
                ColumnData::FloatVector {
                    dim: 2,
                    values: ids
                        .iter()
                        .flat_map(|id| [model[id], 0.0])
                        .collect::<Vec<f32>>()
                        .into(),
                }
            );
            drop(c);
            for (snapshot, expected) in &previous_snapshots {
                assert_eq!(
                    &snapshot.search(req.clone(), db.compute()).unwrap(),
                    expected
                );
            }
        }
        db.close();
        let reopened = Db::new(
            DataDir::open(root.path()).unwrap(),
            Compute::for_host().unwrap(),
        )
        .unwrap();
        assert_storage_mapping(&reopened.collection("", "c").unwrap().read());
        reopened.close();
    }

    #[test]
    fn bounded_tail_merges_keep_old_blocks_and_do_not_filter_dead_rows() {
        let dim = 32768;
        let mut rng = Rng(11);
        let schema = collection(&mut rng, 2).schema.clone();
        let mut schema = schema;
        schema.fields[1].dim = Some(dim as i64);
        let mut c = Collection::new("c", schema).unwrap();
        let mut snapshots = Vec::new();
        for step in 0..80 {
            c.insert(InsertBatch {
                num_rows: 1,
                columns: vec![
                    ("id".into(), InputValues::Int(vec![step % 3])),
                    (
                        "v".into(),
                        InputValues::FloatVector {
                            dim,
                            values: vec![step as f32; dim],
                        },
                    ),
                ],
            })
            .unwrap();
            let snapshot = c.read_snapshot();
            assert!(snapshot.chunks.iter().all(|chunk| chunk.live.len <= 32));
            assert_eq!(
                snapshot
                    .chunks
                    .iter()
                    .map(|chunk| chunk.live.len)
                    .sum::<usize>(),
                step as usize + 1
            );
            assert!(snapshot.chunks.len() <= (step as usize + 1).div_ceil(32) + 5);
            snapshots.push(snapshot);
        }
        for (step, snapshot) in snapshots.iter().enumerate() {
            assert_eq!(
                snapshot
                    .chunks
                    .iter()
                    .map(|chunk| chunk.live.len)
                    .sum::<usize>(),
                step + 1
            );
            assert_eq!(
                snapshot
                    .chunks
                    .iter()
                    .map(|chunk| (0..chunk.live.len)
                        .filter(|&row| chunk.live.get(row))
                        .count())
                    .sum::<usize>(),
                (step + 1).min(3)
            );
        }
    }

    #[test]
    fn invalid_publication_mapping_rejects_cached_reads_and_writes_before_changing_sources() {
        use crate::{DataDir, Db};
        for mode in 0..6 {
            let root = tempfile::tempdir().unwrap();
            let mut rng = Rng(5);
            let db = Db::new(
                DataDir::open(root.path()).unwrap(),
                Compute::for_host().unwrap(),
            )
            .unwrap();
            db.create_collection("", "c", collection(&mut rng, 2).schema.clone())
                .unwrap();
            db.insert(
                "",
                "c",
                InsertBatch {
                    num_rows: 2,
                    columns: vec![
                        ("id".into(), InputValues::Int(vec![1, 2])),
                        (
                            "v".into(),
                            InputValues::FloatVector {
                                dim: 2,
                                values: vec![1.0, 0.0, 2.0, 0.0],
                            },
                        ),
                    ],
                },
            )
            .unwrap();
            let handle = db.collection("", "c").unwrap();
            let mut c = handle.write();
            c.persistent_mut().unwrap().freeze_active(false).unwrap();
            let work = c.persistent().unwrap().front().unwrap();
            let materialized = work.table.materialize(c.schema()).unwrap();
            let mut pieces =
                super::decode_pieces(c.schema(), materialized.data.as_ref().unwrap()).unwrap();
            let mut mapping = materialized.mapping;
            match mode {
                0 => mapping.swap(0, 1),
                1 => mapping[0] = Some(8),
                2 => mapping[0] = None,
                3 => {
                    mapping.pop();
                }
                4 => pieces[0].norms = FloatBuf::default(),
                _ => pieces[0].data.seqs[0] += 1,
            }
            let manifest = c.persistent().unwrap().manifest.clone();
            let sources: Vec<_> = c.chunks.values().map(|c| c.source).collect();
            let seq = c.next_seq;
            assert!(
                c.publish_generation(&work, manifest.clone(), &mapping, pieces, false)
                    .is_err()
            );
            assert_eq!(c.persistent().unwrap().manifest, manifest);
            assert_eq!(
                c.chunks.values().map(|c| c.source).collect::<Vec<_>>(),
                sources
            );
            assert!(matches!(c.require_loaded(), Err(EngineError::Storage(_))));
            drop(c);
            assert!(matches!(
                db.collection("", "c"),
                Err(EngineError::Storage(_))
            ));
            assert!(matches!(
                db.delete("", "c", &[Pk::Int64(1)]),
                Err(EngineError::Storage(_))
            ));
            assert_eq!(handle.read().next_seq, seq);
            db.close();
        }
    }

    #[test]
    fn snapshots_share_columns_and_only_pin_get_matches() {
        let mut rng = Rng(7);
        let mut c = collection(&mut rng, 2);
        let snapshot = c.read_snapshot();
        assert_eq!(snapshot.chunks.len(), c.chunks.len());
        for (old, current) in snapshot.chunks.iter().zip(c.chunks.values()) {
            assert!(Arc::ptr_eq(&old.data, &current.data));
        }
        let at = *c.pk_index.get(&Pk::Int64(1)).unwrap();
        let get = c
            .prepare_get(&[Pk::Int64(1), Pk::Int64(1), Pk::Int64(-1)], &[])
            .unwrap();
        assert_eq!(get.snapshot.chunks.len(), 1);
        assert_eq!(get.refs.len(), 2);
        assert!(Arc::ptr_eq(
            &get.snapshot.chunks[0].data,
            &c.chunks[&at.chunk].data
        ));
        c.delete_at_seq(&[Pk::Int64(1)], c.next_seq, None).unwrap();
        assert!(!c.chunks[&at.chunk].live.get(at.row));
        assert!(snapshot.chunks[at.chunk].live.get(at.row));
        assert!(Arc::ptr_eq(
            &snapshot.chunks[at.chunk].data,
            &c.chunks[&at.chunk].data
        ));
        assert_eq!(get.read().rows.pks, [Pk::Int64(1), Pk::Int64(1)]);
        assert!(
            c.prepare_get(&[Pk::Int64(-1)], &[])
                .unwrap()
                .snapshot
                .chunks
                .is_empty()
        );
    }

    use std::num::NonZeroUsize;

    use crate::data::{InputValues, InsertBatch};
    use crate::schema::FieldSchema;

    struct Rng(u32);

    impl Rng {
        fn next(&mut self) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            self.0
        }

        fn below(&mut self, n: usize) -> usize {
            self.next() as usize % n
        }
    }

    fn collection(rng: &mut Rng, dim: usize) -> Collection {
        let schema = CollectionSchema {
            functions: Vec::new(),
            fields: vec![
                FieldSchema {
                    is_primary: true,
                    ..FieldSchema::new("id", DataType::Int64)
                },
                FieldSchema {
                    dim: Some(dim as i64),
                    ..FieldSchema::new("v", DataType::FloatVector)
                },
            ],
            enable_dynamic_field: false,
            properties: Vec::new(),
        };
        let mut c = Collection::new("c", schema).unwrap();
        let insert = |c: &mut Collection, rng: &mut Rng, pks: Vec<i64>| {
            // 取值很少的分量制造大量并列，偶尔插入 NaN、±inf 与 ±0 分量。
            let values = (0..pks.len() * dim)
                .map(|_| special_or(rng, 40, |r| (r % 4) as f32 - 1.5))
                .collect();
            c.insert(InsertBatch {
                num_rows: pks.len(),
                columns: vec![
                    ("id".to_owned(), InputValues::Int(pks)),
                    ("v".to_owned(), InputValues::FloatVector { dim, values }),
                ],
            })
            .unwrap();
        };
        // 第一批随后被整批覆盖：行块中可能没有任何存活行。
        insert(&mut c, rng, (0..20).collect());
        insert(&mut c, rng, (0..20).collect());
        for _ in 0..rng.below(8) {
            let n = rng.below(40);
            let pks = (0..n).map(|_| rng.below(200) as i64).collect::<Vec<_>>();
            let mut seen = std::collections::HashSet::new();
            let pks = pks.into_iter().filter(|p| seen.insert(*p)).collect();
            insert(&mut c, rng, pks);
        }
        c
    }

    /// 每个分量只取一次随机数：前 5 个取值依次给 NaN（带 payload）、±inf、±0，其余由 `finite`
    /// 给出有限值。随机数的消耗与只生成有限值时相同，共用本辅助函数的用例的数据布局不变。
    fn special_or(rng: &mut Rng, range: usize, finite: impl Fn(usize) -> f32) -> f32 {
        match rng.below(range) {
            0 => f32::from_bits(0x7fc0_0123),
            1 => f32::INFINITY,
            2 => f32::NEG_INFINITY,
            3 => -0.0,
            4 => 0.0,
            r => finite(r),
        }
    }

    /// 与独立参照比较时的分数键：NaN 的符号与 payload 不受保证（见 flat 模块说明），
    /// 只要求仍是 NaN；其余分数逐位比较。
    fn nan_equivalent(score: f32) -> u32 {
        if score.is_nan() {
            f32::NAN.to_bits()
        } else {
            score.to_bits()
        }
    }

    /// 独立的参照：每个存活行逐个打分，按名次稳定排序（扫描顺序即位置顺序）。
    fn reference(c: &Collection, req: &SearchRequest, metric: Metric) -> Vec<Vec<(u32, Pk)>> {
        let QueryVectors::Dense(vectors) = &req.vectors else {
            unreachable!()
        };
        vectors
            .iter()
            .map(|v| {
                let q = flat::Query::new(metric, v);
                let mut scored = Vec::new();
                for chunk in c.chunks.values() {
                    let (dim, values, _) = vector_values(&chunk.columns[c.vector_pos.unwrap()]);
                    for row in 0..chunk.live.len {
                        if chunk.live.get(row) {
                            let cand = &values[row * dim..(row + 1) * dim];
                            let pk = pk_at(&chunk.columns[c.pk_pos], row);
                            scored.push((q.score(cand, flat::norm(cand)), chunk.orders[row], pk));
                        }
                    }
                }
                scored.sort_by(|a, b| flat::rank(metric, a.0, b.0).then(a.1.cmp(&b.1)));
                scored
                    .into_iter()
                    .take(req.limit.saturating_add(req.offset))
                    .skip(req.offset)
                    .map(|(s, _, pk)| (nan_equivalent(s), pk))
                    .collect()
            })
            .collect()
    }

    /// 布尔树的按块求值（`filter_source`）：同源多块中只要一块出错就整体回到整源路径，报错与整源遍历顺序下
    /// 的第一个越界值相同，不会只报某一块、也不会把其余块的部分结果当作成功；越界值只在已删除的行上时成功。
    #[test]
    fn chunked_filter_falls_back_to_source_order_when_any_chunk_fails() {
        let schema = CollectionSchema {
            functions: Vec::new(),
            fields: vec![
                FieldSchema {
                    is_primary: true,
                    ..FieldSchema::new("id", DataType::Int64)
                },
                FieldSchema {
                    dim: Some(1),
                    ..FieldSchema::new("v", DataType::FloatVector)
                },
                FieldSchema::new("age", DataType::Int64),
            ],
            enable_dynamic_field: false,
            properties: Vec::new(),
        };
        // 2^53 + 1 与 2^53 + 3 都不能精确转成 double，与浮点字面量比较时报出该值。
        let build = |batches: &[&[(i64, i64)]]| {
            let mut c = Collection::new("c", schema.clone()).unwrap();
            for rows in batches {
                c.insert(InsertBatch {
                    num_rows: rows.len(),
                    columns: vec![
                        (
                            "id".to_owned(),
                            InputValues::Int(rows.iter().map(|r| r.0).collect()),
                        ),
                        (
                            "v".to_owned(),
                            InputValues::FloatVector {
                                dim: 1,
                                values: vec![0.0; rows.len()],
                            },
                        ),
                        (
                            "age".to_owned(),
                            InputValues::Int(rows.iter().map(|r| r.1).collect()),
                        ),
                    ],
                })
                .unwrap();
            }
            c
        };
        let first: &[(i64, i64)] = &[(1, 1), (2, 9_007_199_254_740_995), (3, 3)];
        let second: &[(i64, i64)] = &[(4, 4), (5, 9_007_199_254_740_993), (6, 6)];
        let expr = "age > 0.5 or age == 1";
        let split = build(&[first, second])
            .read_snapshot()
            .query(expr, &[], None, 0)
            .unwrap_err();
        let whole = build(&[&[first, second].concat()])
            .read_snapshot()
            .query(expr, &[], None, 0)
            .unwrap_err();
        assert_eq!(split.to_string(), whole.to_string());
        assert!(split.to_string().contains("9007199254740995"), "{split}");
        // 越界值只在第二块：第一块单独成功，结果仍是整源的报错。
        let late = build(&[&[(1, 1), (3, 3)], second])
            .read_snapshot()
            .query(expr, &[], None, 0)
            .unwrap_err();
        assert!(late.to_string().contains("9007199254740993"), "{late}");
        let mut dead = build(&[first, second]);
        dead.delete_from_db(&[Pk::Int64(2), Pk::Int64(5)]).unwrap();
        assert_eq!(
            dead.read_snapshot()
                .query(expr, &[], None, 0)
                .unwrap()
                .rows
                .pks,
            [Pk::Int64(1), Pk::Int64(3), Pk::Int64(4), Pk::Int64(6)]
        );
    }

    /// Query 有 limit 时的快路径：`presorted` 成立的块序下，按收集顺序取前 end 条与原先「稳定排序再截断」
    /// 逐位相同；随机块里有乱序、重叠、相接与非原始代，判定两种结果都要出现。
    #[test]
    fn presorted_chunks_take_the_same_rows_as_a_stable_sort() {
        let mut rng = Rng(0x2468_ace1);
        let (mut fast, mut slow) = (0, 0);
        for _ in 0..2000 {
            let mut spans = Vec::new();
            let mut start: usize = 0;
            for _ in 0..rng.below(5) {
                // 多数相接递增，少数回退或重叠，偶尔换源名次或非原始代。
                start = match rng.below(6) {
                    0 => start.saturating_sub(rng.below(8)),
                    _ => start + rng.below(3),
                };
                let rows = rng.below(70);
                spans.push((rng.below(4) / 3, u64::from(rng.below(10) == 0), start, rows));
                start += rows;
            }
            let mut refs = Vec::new();
            for (chunk, &(_, generation, start, rows)) in spans.iter().enumerate() {
                for row in 0..rows {
                    if rng.below(3) == 0 {
                        continue;
                    }
                    // 非原始代的位次来自 `orders`，与行号无关。
                    let order = if generation == 0 {
                        start + row
                    } else {
                        rng.below(300)
                    };
                    refs.push(RowRef {
                        order: order as u64,
                        chunk,
                        row,
                    });
                }
            }
            if !presorted(spans.iter().copied()) {
                slow += 1;
                continue;
            }
            fast += 1;
            let mut expected = refs.clone();
            expected.sort_by_key(|r| (spans[r.chunk].0, r.order));
            for end in [
                1,
                2,
                refs.len().max(1),
                refs.len() + 1,
                1 + rng.below(refs.len().max(1)),
            ] {
                let pos = |v: &[RowRef]| {
                    v.iter()
                        .take(end)
                        .map(|r| (r.chunk, r.row))
                        .collect::<Vec<_>>()
                };
                assert_eq!(pos(&refs), pos(&expected), "spans={spans:?} end={end}");
            }
        }
        assert!(fast > 100 && slow > 100, "fast={fast} slow={slow}");
    }

    /// 0005「验证」：行块边界落在 chunk 内部、行块中没有存活行、各种查询条数与 limit / offset、
    /// 并列、±0、±inf 与 NaN 下，各行块划分与线程数的结果与串行、与逐条打分的独立参照都逐位相同。
    /// NaN 只要求同为 NaN（[`nan_equivalent`]）：一片查询的条数决定走哪个批量核，随切片而变，
    /// 而 NaN 的符号与 payload 随代码生成而变，对外不作保证（flat.rs 模块说明）。
    #[test]
    fn parallel_search_matches_serial_reference() {
        let mut rng = Rng(0x1234_5678);
        let pools = [1, 3].map(|n| Compute::new(NonZeroUsize::new(n).unwrap()).unwrap());
        for case in 0..400 {
            // 33 维有两段完整的 16 路累加，单条核与批量核的 NaN 位模式可在此分叉。
            let dim = [1, 3, 17, 33][case % 4];
            let c = collection(&mut rng, dim);
            let metric = [Metric::L2, Metric::Ip, Metric::Cosine][rng.below(3)];
            // 70 条：固定块长时每波 MIN_WAVE_GROUPS 组、分多波，最后一波带不满一组的余数；
            // Auto 时一波放下全部查询。
            // 70 条配 limit 500 或 offset 500 时，候选数与查询数 × take 达到 PARALLEL_MERGE_MIN，
            // 覆盖并行合并与并行收尾；其余组合走串行合并与收尾。
            let nq = [1, 3, 4, 5, 9, 70][rng.below(6)];
            let (limit, offset) =
                [(0, 0), (1, 0), (5, 2), (10, 0), (3, 40), (500, 0), (7, 500)][rng.below(7)];
            let vectors = (0..nq)
                .map(|_| {
                    (0..dim)
                        .map(|_| special_or(&mut rng, 20, |r| (r % 4) as f32 - 1.5))
                        .collect()
                })
                .collect();
            let req = SearchRequest {
                anns_field: None,
                vectors: QueryVectors::Dense(vectors),
                metric_type: Some(metric.as_str().to_owned()),
                limit,
                offset,
                output_fields: Vec::new(),
                params: Default::default(),
                negative_top_k: false,
            };
            let expected = reference(&c, &req, metric);
            let run = |pool, blocking| -> Vec<Vec<(u32, Pk)>> {
                c.search_in_blocks(req.clone(), pool, blocking)
                    .unwrap()
                    .hits
                    .iter()
                    .map(|h| {
                        h.scores
                            .iter()
                            .map(|s| nan_equivalent(*s))
                            .zip(h.rows.pks.iter().cloned())
                            .collect()
                    })
                    .collect()
            };
            // 单线程、单个行块即串行计算。
            let serial = run(&pools[0], Blocking::Fixed(usize::MAX));
            assert_eq!(serial, expected, "case {case}, serial");
            // Auto 用很小的基础块长，让测试规模的集合也经过 scoped_rows_per_block 的放大与块数下限。
            let blockings = [1, 2, 7, 64, 10_000]
                .map(Blocking::Fixed)
                .into_iter()
                .chain([1, 3].map(Blocking::Auto));
            for blocking in blockings {
                for pool in &pools {
                    let got = run(pool, blocking);
                    assert_eq!(got, serial, "case {case}, {blocking:?}");
                }
            }
        }
    }

    /// 0005「top-k 的范围」：小 take 不改变切分；大 take 时块至少是 take 的 64 倍，
    /// 但查询组少时仍保留足以填满计算池的块数。
    #[test]
    fn scoped_rows_per_block_grows_with_take_but_keeps_the_pool_busy() {
        let base = BLOCK_ELEMS / 128;
        // 128 维、100 万行、16 线程：limit 10 / 100 不变。
        assert_eq!(scoped_rows_per_block(base, 10, 1_000_000, 16, 1000), base);
        assert_eq!(scoped_rows_per_block(base, 100, 1_000_000, 16, 1000), base);
        // limit 1000：块为 64 000 行；nq 1 时块数不少于线程数（62 500 行，16 块）。
        assert_eq!(
            scoped_rows_per_block(base, 1000, 1_000_000, 16, 1000),
            64_000
        );
        assert_eq!(scoped_rows_per_block(base, 1000, 1_000_000, 16, 1), 62_500);
        // 10 万行：nq 1000 时 2 块，由查询切片填满计算池；nq 8（2 组）时至少 8 块。
        assert_eq!(scoped_rows_per_block(base, 1000, 100_000, 16, 1000), 64_000);
        assert_eq!(scoped_rows_per_block(base, 1000, 100_000, 16, 8), 12_500);
        // 行数少于基础块时不变；极大的 take 不溢出。
        assert_eq!(scoped_rows_per_block(base, 1000, 5_000, 16, 1), base);
        assert_eq!(
            scoped_rows_per_block(base, usize::MAX, 1_000_000, 1, 1),
            1_000_000
        );
    }

    /// 0005「查询组分波提交」：每波的查询组数只由线程数与块数决定，同时存活的候选数与查询条数无关。
    #[test]
    fn groups_per_wave_fills_the_pool_without_depending_on_nq() {
        // 小 limit：在候选预算内放到上限。
        assert_eq!(groups_per_wave(10, 123, 10, 4), 4);
        assert_eq!(groups_per_wave(10, 13, 10, 4), 4);
        assert_eq!(groups_per_wave(1, 0, 10, 4), 4);
        // 预算只够几组时按预算。
        assert_eq!(groups_per_wave(10, 123, 1024, 4), 1);
        assert_eq!(groups_per_wave(10, 13, 1024, 4), 4);
        // 大 limit：预算不够一组，退回只填满计算池。
        assert_eq!(groups_per_wave(10, 123, 16384, 4), 1);
        assert_eq!(groups_per_wave(10, 3, 16384, 4), 4);
        assert_eq!(groups_per_wave(10, 1, 16384, 4), 10);
        assert_eq!(groups_per_wave(10, 1, usize::MAX, 4), 10);
        // 工作量允许更多组时仍受候选预算约束。
        assert_eq!(groups_per_wave(16, 4, 10, 80), 80);
        assert_eq!(groups_per_wave(16, 4, 10, usize::MAX), 512);
    }

    /// 一波的工作量有上限：大集合维持原来的组数，数据少或维度低时放大；维度很低时按下限计。
    #[test]
    fn a_wave_grows_until_it_holds_enough_work() {
        assert_eq!(max_wave_groups(16, 1_000_000, 128), MIN_WAVE_GROUPS);
        assert_eq!(max_wave_groups(16, 1_000_000, 768), MIN_WAVE_GROUPS);
        assert_eq!(max_wave_groups(16, 1_000_000, 32), 8);
        assert_eq!(max_wave_groups(16, 100_000, 32), 83);
        assert_eq!(max_wave_groups(16, 100_000, 8), 83);
        // 随线程数成比例：一波的时长不随线程数变化。
        assert_eq!(max_wave_groups(8, 100_000, 32), 41);
        assert_eq!(max_wave_groups(1, 100_000, 32), 5);
        assert_eq!(
            max_wave_groups(1, 0, 8),
            WAVE_ELEMS / (flat::BATCH * DIM_FLOOR)
        );
        assert_eq!(max_wave_groups(16, usize::MAX, 8), MIN_WAVE_GROUPS);
    }

    /// 块长按维度定，维度很低时按下限计：否则 10 万行 8 维只有一块，查询少时填不满计算池。
    #[test]
    fn low_dimensions_do_not_make_longer_blocks() {
        let mut rng = Rng(0x5eed_0010);
        for (dim, rows) in [(1, 32_768), (8, 32_768), (32, 32_768), (33, 31_775)] {
            let blocking = collection(&mut rng, dim).read_snapshot().blocking(None);
            assert!(
                matches!(blocking, Blocking::Auto(r) if r == rows),
                "{dim}: {blocking:?}"
            );
        }
    }

    /// 均分不改变块数，各块相差不到一块的零头。
    #[test]
    fn even_blocks_keep_the_count_and_drop_the_tiny_tail() {
        assert_eq!(even_blocks(100_000, 32_768), 25_000);
        assert_eq!(even_blocks(1, 32_768), 1);
        assert_eq!(even_blocks(0, 32_768), 1);
        for scanned in [1, 7, 8192, 99_999, 1_000_000] {
            for rows in [1, 3, 8192, 32_768, usize::MAX] {
                let even = even_blocks(scanned, rows);
                assert!(even <= rows.max(1));
                assert_eq!(
                    scanned.div_ceil(even),
                    scanned.div_ceil(rows),
                    "{scanned} {rows}"
                );
            }
        }
    }

    /// 整组拒绝只在每个分数都严格更差时成立：并列、NaN、±0 与尚无门槛都交给逐个判定。
    #[test]
    fn a_group_is_rejected_only_when_every_score_is_strictly_worse() {
        for (metric, better, worse) in [(Metric::L2, 1.0, 3.0), (Metric::Ip, 3.0, 1.0)] {
            let mut top = TopK::new(metric, 1);
            assert!(!top.rejects_all(&[worse; flat::PACK]));
            let at = |row| {
                RankedRow::dense(
                    0,
                    RowRef {
                        order: row as u64,
                        chunk: 0,
                        row,
                    },
                )
            };
            for row in 0..64 {
                top.push(2.0, || at(row));
            }
            assert!(top.rejects_all(&[worse; flat::PACK]));
            for i in 0..flat::PACK {
                for odd in [better, 2.0, f32::NAN] {
                    let mut scores = [worse; flat::PACK];
                    scores[i] = odd;
                    assert!(!top.rejects_all(&scores), "{metric:?} {i} {odd}");
                }
            }
        }
        let mut top = TopK::new(Metric::L2, 1);
        for row in 0..64 {
            top.push(0.0, || {
                RankedRow::dense(
                    0,
                    RowRef {
                        order: row as u64,
                        chunk: 0,
                        row,
                    },
                )
            });
        }
        assert!(!top.rejects_all(&[-0.0; flat::PACK]));
    }

    /// 一波中同时存活的候选数不超过 max(只填满计算池时的数量, WAVE_CANDIDATES)，与 nq 无关。
    #[test]
    fn wave_candidates_stay_within_the_budget() {
        for threads in [1usize, 2, 4, 10, 16, 64] {
            for blocks in [1usize, 2, 3, 13, 48, 123, 1221] {
                for take in [0usize, 1, 10, 100, 1000, 16384, 1 << 20] {
                    let keep = (take * 2).max(64);
                    let fill = threads.div_ceil(blocks);
                    let per_wave = groups_per_wave(threads, blocks, take, usize::MAX);
                    assert!(per_wave >= fill, "{threads} {blocks} {take}");
                    let alive = per_wave * flat::BATCH * blocks * keep;
                    let bound = (fill * flat::BATCH * blocks * keep).max(WAVE_CANDIDATES);
                    assert!(
                        alive <= bound,
                        "{threads} {blocks} {take}: {alive} > {bound}"
                    );
                }
            }
        }
    }

    /// 图检索一波中同时存活的候选数不超过 max(只填满计算池时的数量, WAVE_CANDIDATES)，与 nq 无关（0005）。
    #[test]
    fn graph_wave_candidates_stay_within_the_budget() {
        for threads in [1usize, 2, 4, 10, 16, 64] {
            for segments in [1usize, 2, 3, 13, 48, 1221] {
                for take in [0usize, 1, 10, 100, 999, 16384, 1 << 20] {
                    let keep = (take * 2).max(64);
                    let fill = threads.div_ceil(segments);
                    let per_wave = graph_queries_per_wave(threads, segments, take);
                    assert!(per_wave >= fill, "{threads} {segments} {take}");
                    let alive = per_wave * segments * keep;
                    let bound = (fill * segments * keep).max(WAVE_CANDIDATES);
                    assert!(
                        alive <= bound,
                        "{threads} {segments} {take}: {alive} > {bound}"
                    );
                }
            }
        }
        // 评审举的例子：10 段、take 999，一波不再是全部查询。
        assert_eq!(graph_queries_per_wave(10, 10, 999), 26);
    }

    /// 片按顺序覆盖整波、起点对齐到 BATCH；块数少于线程数时叶子数（片数 × 块数）填满计算池。
    #[test]
    fn wave_slices_fill_the_pool_when_blocks_are_few() {
        for threads in [1usize, 2, 10, 16, 64] {
            for blocks in [1usize, 2, 3, 13, 48] {
                for (start, len) in [
                    (0usize, 1usize),
                    (0, 4),
                    (0, 5),
                    (8, 16),
                    (16, 70),
                    (0, 1000),
                ] {
                    let wave = start..start + len;
                    let slices: Vec<_> = wave_slices(wave.clone(), threads, blocks).collect();
                    let mut next = wave.start;
                    for slice in &slices {
                        assert_eq!(slice.start, next);
                        assert_eq!(slice.start % flat::BATCH, 0);
                        assert!(!slice.is_empty());
                        next = slice.end;
                    }
                    assert_eq!(next, wave.end);
                    let groups = len.div_ceil(flat::BATCH);
                    let want = (groups * blocks).min((2 * threads).max(blocks));
                    assert!(
                        slices.len() * blocks >= want,
                        "{threads} {blocks} {len}: {} slices",
                        slices.len()
                    );
                    assert!(slices.len() <= groups);
                }
            }
        }
    }

    /// TopK 与「对全部分数按名次稳定排序、取前 take 个」逐位相同：并列、±0、±inf、NaN（含负 NaN）都覆盖。
    #[test]
    fn top_k_matches_stable_sort() {
        let mut x = 0x9e37_79b9_u32;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        let palette = [
            0.0,
            -0.0,
            1.0,
            1.0,
            2.5,
            -3.0,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NAN,
            -f32::NAN,
        ];
        for case in 0..3000 {
            let metric = [Metric::L2, Metric::Ip, Metric::Cosine][case % 3];
            let n = (next() % 300) as usize;
            let scored: Vec<(f32, RankedRow)> = (0..n)
                .map(|i| {
                    let r = next();
                    let score = if r % 4 == 0 {
                        palette[(r / 4) as usize % palette.len()]
                    } else {
                        (r % 17) as f32 / 4.0
                    };
                    (
                        score,
                        RankedRow {
                            source_rank: 0,
                            exact: 0,
                            first_hit: 0,
                            at: RowRef {
                                order: i as u64,
                                chunk: i / 50,
                                row: i % 50,
                            },
                        },
                    )
                })
                .collect();
            let take = match case % 5 {
                0 => 0,
                1 => n,
                2 => n + 3,
                _ => (next() % 80) as usize,
            };
            let mut expected = scored.clone();
            expected.sort_by(|a, b| flat::rank(metric, a.0, b.0));
            expected.truncate(take);
            let mut top = TopK::new(metric, take);
            for (s, pos) in &scored {
                top.push(*s, || *pos);
            }
            let got = top.finish();
            let bits = |v: &[(f32, RankedRow)]| {
                v.iter().map(|(s, p)| (s.to_bits(), *p)).collect::<Vec<_>>()
            };
            assert_eq!(bits(&got), bits(&expected), "case {case}");
        }
    }

    #[test]
    fn top_k_reads_position_only_when_score_can_reach_the_bound() {
        let position = |source_rank, order| RankedRow {
            source_rank,
            exact: 0,
            first_hit: 0,
            at: RowRef {
                order,
                chunk: 1,
                row: 2,
            },
        };
        let bound_pos = position(3, 9);
        let earlier = position(2, 99);
        let later = position(4, 0);
        for metric in [Metric::L2, Metric::Ip, Metric::Cosine] {
            let (better, worse) = if metric.higher_is_better() {
                (2.0, 0.0)
            } else {
                (0.0, 2.0)
            };
            for (bound, score, pos, reads, accepted) in [
                (1.0, worse, earlier, false, false),
                (1.0, better, later, true, true),
                (1.0, 1.0, earlier, true, true),
                (1.0, 1.0, bound_pos, true, false),
                (1.0, 1.0, later, true, false),
                (0.0, -0.0, earlier, true, true),
                (-0.0, 0.0, later, true, false),
                (1.0, f32::NAN, earlier, false, false),
                (f32::NAN, 1.0, later, true, true),
                (f32::NAN, -f32::NAN, earlier, true, true),
                (f32::NAN, f32::NAN, later, true, false),
                (f32::INFINITY, f32::INFINITY, earlier, true, true),
            ] {
                let mut top = TopK::new(metric, 1);
                top.candidates.push((bound, bound_pos));
                top.bound = Some((bound, bound_pos));
                let called = std::cell::Cell::new(false);
                top.push(score, || {
                    called.set(true);
                    pos
                });
                assert_eq!(called.get(), reads, "{metric:?}: {score} / {bound}");
                assert_eq!(top.candidates.len(), 1 + usize::from(accepted));
            }
            TopK::new(metric, 0).push(1.0, || panic!("zero take must not read a position"));
            let mut unbounded = TopK::new(metric, 1);
            unbounded.push(f32::NAN, || earlier);
            assert_eq!(unbounded.candidates[0].1, earlier);
        }
    }

    #[test]
    fn top_k_keeps_full_source_and_position_order_with_lazy_candidates() {
        let mut rng = Rng(0x8765_4321);
        for metric in [Metric::L2, Metric::Ip, Metric::Cosine] {
            for take in [0, 1, 10, 65, 500] {
                let palette = [
                    0.0,
                    -0.0,
                    1.0,
                    -1.0,
                    f32::INFINITY,
                    f32::NEG_INFINITY,
                    f32::NAN,
                    -f32::NAN,
                ];
                let scored: Vec<_> = (0..300)
                    .map(|row| {
                        (
                            palette[rng.below(palette.len())],
                            RankedRow {
                                source_rank: rng.below(5),
                                exact: 0,
                                first_hit: 0,
                                at: RowRef {
                                    order: rng.below(20) as u64,
                                    chunk: rng.below(4),
                                    row,
                                },
                            },
                        )
                    })
                    .collect();
                let mut expected = scored.clone();
                // 保留原先的完整比较，避免模型复用被优化的推入或懒比较。
                expected.sort_by(|a, b| flat::rank(metric, a.0, b.0).then(a.1.cmp(&b.1)));
                expected.truncate(take);
                let mut top = TopK::new(metric, take);
                for (score, pos) in scored {
                    top.push(score, || pos);
                }
                let bits = |rows: &[(f32, RankedRow)]| {
                    rows.iter()
                        .map(|(s, p)| (s.to_bits(), *p))
                        .collect::<Vec<_>>()
                };
                assert_eq!(
                    bits(&top.finish()),
                    bits(&expected),
                    "{metric:?}, take={take}"
                );
            }
        }
    }

    /// 0030：已提交块的倒排在首次检索时缓存；release、create_index、drop_index 后清空并重建。
    /// 作废前取的快照晚到的构建结果不写回槽位（代号已变）。
    /// rerank 链的入口只对 BM25 取负（3.x `hit_score_for_chain`）：BM25 的对外距离是 `-score`，链要正分；
    /// IP 的对外分数原样进入链。同一组行、同一组正分，两种度量进入链后的分数与次序相同。
    #[test]
    fn chain_input_negates_only_bm25_distances() {
        use crate::rerank::chain::{L2Function, Tail};
        let mut c = Collection::new(
            "c",
            CollectionSchema {
                fields: vec![
                    FieldSchema {
                        is_primary: true,
                        ..FieldSchema::new("id", DataType::Int64)
                    },
                    FieldSchema {
                        dim: Some(1),
                        ..FieldSchema::new("v", DataType::FloatVector)
                    },
                ],
                ..Default::default()
            },
        )
        .unwrap();
        c.insert(InsertBatch {
            num_rows: 2,
            columns: vec![
                ("id".into(), InputValues::Int(vec![1, 2])),
                (
                    "v".into(),
                    InputValues::FloatVector {
                        dim: 1,
                        values: vec![1.0, 2.0],
                    },
                ),
            ],
        })
        .unwrap();
        let compute = Compute::new(std::num::NonZeroUsize::MIN).unwrap();
        let snapshot = c.read_snapshot();
        let ip = snapshot
            .rank_route(
                SearchRequest {
                    anns_field: None,
                    vectors: QueryVectors::Dense(vec![vec![1.0]]),
                    metric_type: Some("IP".into()),
                    limit: 10,
                    offset: 0,
                    output_fields: Vec::new(),
                    params: Map::new(),
                    negative_top_k: false,
                },
                &compute,
                RouteFilter {
                    expr: "",
                    timezone: &crate::timezone::TimezoneSource::none(),
                    boost: None,
                },
            )
            .unwrap();
        assert_eq!(ip.0.queries[0].scores, vec![2.0, 1.0]);
        let mut bm25 = RouteRanking(Ranking {
            projection: ip.0.projection.clone(),
            metric: Some(Metric::Bm25),
            queries: ip
                .0
                .queries
                .iter()
                .map(|q| Ranked {
                    refs: q.refs.clone(),
                    scores: q.scores.iter().map(|s| -s).collect(),
                    group_values: None,
                    public: None,
                    ids: None,
                })
                .collect(),
            boosted: false,
        });
        let merged = |route: &RouteRanking, normalize: bool| {
            let result = hybrid_merge(
                &snapshot.schema,
                &[(&snapshot, route)],
                HybridMerge::Function(&L2Function::Weighted {
                    weights: vec![1.0],
                    normalize,
                }),
                Tail {
                    limit: 10,
                    offset: 0,
                    group: None,
                },
                &[],
            )
            .unwrap();
            let hits = &result.hits[0];
            (hits.rows.pks.clone(), hits.public_scores.clone().unwrap())
        };
        let (pks, scores) = merged(&bm25, false);
        assert_eq!(pks, vec![Pk::Int64(2), Pk::Int64(1)]);
        assert_eq!(scores, vec![2.0, 1.0]);
        assert_eq!(merged(&ip, false), (pks.clone(), scores));
        // 归一化：BM25 是 `2·atan(x)/π`，IP 是 `0.5 + atan(x)/π`。
        let pi = std::f64::consts::PI;
        assert_eq!(
            merged(&bm25, true).1,
            vec![2.0 * 2f64.atan() / pi, 2.0 * 1f64.atan() / pi]
        );
        assert_eq!(
            merged(&ip, true).1,
            vec![0.5 + 2f64.atan() / pi, 0.5 + 1f64.atan() / pi]
        );
        // 有 boost 时链读 `public`（已是对外距离），同样取负。
        bm25.0.queries[0].public = Some(vec![-4.0, -3.0]);
        assert_eq!(merged(&bm25, false).1, vec![4.0, 3.0]);
    }

    #[test]
    fn sparse_postings_cache_follows_release_and_index_changes() {
        use crate::{Compute, DataDir, Db};
        let root = tempfile::tempdir().unwrap();
        let db = Db::new(
            DataDir::open(root.path()).unwrap(),
            Compute::new(std::num::NonZeroUsize::MIN).unwrap(),
        )
        .unwrap();
        db.create_collection(
            "",
            "c",
            CollectionSchema {
                fields: vec![
                    FieldSchema {
                        is_primary: true,
                        ..FieldSchema::new("id", DataType::Int64)
                    },
                    FieldSchema::new("sp", DataType::SparseFloatVector),
                ],
                ..Default::default()
            },
        )
        .unwrap();
        for id in [1, 2] {
            db.insert(
                "",
                "c",
                InsertBatch {
                    num_rows: 1,
                    columns: vec![
                        ("id".into(), InputValues::Int(vec![id])),
                        (
                            "sp".into(),
                            InputValues::SparseFloatVector(vec![vec![(1, id as f32)]]),
                        ),
                    ],
                },
            )
            .unwrap();
            db.flush_collection("", "c").unwrap();
        }
        let handle = db.collection("", "c").unwrap();
        let search = |snapshot: &ReadSnapshot| {
            let result = snapshot
                .search(
                    SearchRequest {
                        anns_field: Some("sp".into()),
                        vectors: QueryVectors::Sparse(vec![vec![(1, 1.0)]]),
                        metric_type: None,
                        limit: 10,
                        offset: 0,
                        output_fields: Vec::new(),
                        params: Map::new(),
                        negative_top_k: false,
                    },
                    db.compute(),
                )
                .unwrap();
            result.hits[0].scores.clone()
        };
        let cached = || {
            handle
                .read()
                .chunks
                .values()
                .filter(|chunk| chunk.data.sparse.get(1).is_some())
                .count()
        };
        let index = || IndexRequest {
            index_type: "SPARSE_INVERTED_INDEX".into(),
            metric_type: Some("IP".into()),
            params: Map::new(),
            search_params: Map::new(),
        };
        assert_eq!(cached(), 0);
        assert_eq!(search(&handle.read().read_snapshot()), vec![2.0, 1.0]);
        assert_eq!(cached(), 2);
        // 命中缓存的检索结果不变。
        assert_eq!(search(&handle.read().read_snapshot()), vec![2.0, 1.0]);

        db.create_index("", "c", "sp", index()).unwrap();
        assert_eq!(cached(), 0);
        assert_eq!(search(&handle.read().read_snapshot()), vec![2.0, 1.0]);
        assert_eq!(cached(), 2);

        handle.write().release();
        assert_eq!(cached(), 0);
        db.drop_index("", "c", "sp", "").unwrap();
        assert_eq!(cached(), 0);
        handle.write().load().unwrap();
        // 作废之前取的快照：它的构建结果不写回。
        let stale = handle.read().read_snapshot();
        handle.write().release();
        assert_eq!(search(&stale), vec![2.0, 1.0]);
        assert_eq!(cached(), 0);
        assert_eq!(search(&handle.read().read_snapshot()), vec![2.0, 1.0]);
        assert_eq!(cached(), 2);
        db.close();
    }

    #[test]
    fn active_chunks_share_decoded_arc_across_cascade_merges_and_drop_old_batches() {
        use crate::{Compute, DataDir, Db};
        let root = tempfile::tempdir().unwrap();
        let db = Db::new(
            DataDir::open(root.path()).unwrap(),
            Compute::for_host().unwrap(),
        )
        .unwrap();
        let mut pk = FieldSchema::new("id", DataType::Int64);
        pk.is_primary = true;
        let mut vec_f = FieldSchema::new("v", DataType::FloatVector);
        vec_f.dim = Some(2);
        let schema = CollectionSchema {
            fields: vec![
                pk,
                vec_f,
                FieldSchema::new("tag", DataType::VarChar),
                FieldSchema::new("j", DataType::Json),
            ],
            enable_dynamic_field: true,
            ..Default::default()
        };
        db.create_collection("", "c", schema).unwrap();
        let handle = db.collection("", "c").unwrap();
        let make_batch = |ids: &[i64], tags: &[&str], json_vals: &[&[u8]], ver: i64| InsertBatch {
            num_rows: ids.len(),
            columns: vec![
                ("id".into(), InputValues::Int(ids.to_vec())),
                (
                    "v".into(),
                    InputValues::FloatVector {
                        dim: 2,
                        values: ids.iter().flat_map(|&i| [i as f32, ver as f32]).collect(),
                    },
                ),
                (
                    "tag".into(),
                    InputValues::Str(tags.iter().map(|s| (*s).to_owned()).collect()),
                ),
                (
                    "j".into(),
                    InputValues::Json(json_vals.iter().map(|b| (*b).to_vec()).collect()),
                ),
                (
                    "dyn_k".into(),
                    InputValues::Int(ids.iter().map(|i| i * 100 + ver).collect()),
                ),
            ],
        };
        let assert_shared = |col: &Collection| {
            let p = col.persistent().unwrap();
            let active_source = p.active.source;
            let active_chunks: Vec<_> = col
                .chunks
                .values()
                .filter(|c| c.source == active_source)
                .collect();
            let mem_batches = p.active.read_batches();
            assert_eq!(active_chunks.len(), mem_batches.len());
            for (chunk, batch) in active_chunks.iter().zip(mem_batches) {
                assert!(Arc::ptr_eq(&chunk.data.decoded, batch));
            }
        };

        // 触发 2 + 2 -> 4，再 4 + 4 -> 8，以及 2 + 2 + 4 级联尾合并。
        db.insert(
            "",
            "c",
            make_batch(
                &[1, 2],
                &["t1_v1", "t2_v1"],
                &[br#"{"a": 1}"#, br#"{"a": 2}"#],
                1,
            ),
        )
        .unwrap();
        let w1 = {
            let col = handle.read();
            assert_shared(&col);
            // 预热 JsonSafeCache（旧块仅含安全 JSON），后续尾合并写入含大整数 JSON 须重置缓存（0050）。
            let pre = col
                .read_snapshot()
                .query("j[\"a\"] == 1", &["id".into()], Some(10), 0)
                .unwrap();
            assert_eq!(pre.rows.pks, vec![Pk::Int64(1)]);
            Arc::downgrade(&col.persistent().unwrap().active.read_batches()[0])
        };
        db.insert(
            "",
            "c",
            make_batch(
                &[3, 4],
                &["t3_v2", "t4_v2"],
                &[br#"{"a": 1, "big": 9007199254740993}"#, br#"{"a": 4}"#],
                2,
            ),
        )
        .unwrap();
        let w2 = {
            let col = handle.read();
            assert_shared(&col);
            assert!(
                w1.upgrade().is_none(),
                "merged old decoded batch must be dropped immediately"
            );
            // 验证共享尾合并后 JsonSafeCache 正确失效，能按大整数精确语义命中 id=3。
            let after_merge = col
                .read_snapshot()
                .query(
                    "j[\"big\"] == 9007199254740993",
                    &["id".into()],
                    Some(10),
                    0,
                )
                .unwrap();
            assert_eq!(after_merge.rows.pks, vec![Pk::Int64(3)]);
            Arc::downgrade(&col.persistent().unwrap().active.read_batches()[0])
        };
        // 混合覆盖：同批既覆盖 left_id 原有旧行 (id=2)，又含同批重复主键 (id=5 出现两次且值不同)，同时触发 4 + 4 合并。
        db.insert(
            "",
            "c",
            make_batch(
                &[2, 5, 6, 5],
                &["t2_v3", "t5_first_loser", "t6_v3", "t5_second_winner"],
                &[
                    br#"{"a": 20}"#,
                    br#"{"a": 50}"#,
                    br#"{"a": 60}"#,
                    br#"{"a": 55}"#,
                ],
                3,
            ),
        )
        .unwrap();
        {
            let col = handle.read();
            assert_shared(&col);
            assert!(w2.upgrade().is_none());
            assert_eq!(col.count(), 6);
            let result = col
                .read_snapshot()
                .query(
                    "",
                    &["id".into(), "tag".into(), "dyn_k".into()],
                    Some(20),
                    0,
                )
                .unwrap();
            assert_eq!(result.rows.pks.len(), 6);
            // id=2 覆盖旧行保持原位次，id=5 同批重复仅保留最后一条。
            assert_eq!(
                result.rows.pks,
                vec![
                    Pk::Int64(1),
                    Pk::Int64(2),
                    Pk::Int64(3),
                    Pk::Int64(4),
                    Pk::Int64(5),
                    Pk::Int64(6),
                ]
            );
            let tag_col = result
                .rows
                .fields
                .iter()
                .find(|(name, _)| name == "tag")
                .unwrap();
            assert_eq!(
                tag_col.1,
                ColumnData::VarChar(vec![
                    "t1_v1".into(),
                    "t2_v3".into(),
                    "t3_v2".into(),
                    "t4_v2".into(),
                    "t5_second_winner".into(),
                    "t6_v3".into(),
                ])
            );
            let dyn_vals: Vec<i64> = result
                .rows
                .meta
                .as_ref()
                .unwrap()
                .iter()
                .map(|m| m["dyn_k"].as_i64().unwrap())
                .collect();
            assert_eq!(dyn_vals, vec![101, 203, 302, 402, 503, 603]);
        }
        // 多级级联：当前为 8 行块；先写 2 行得 [8, 2]（8-2=6 > 2 不合并），再写 2 行触发 2+2->4 再 8+4->12
        // 一次性吞并全部 2 个已有尾块，同时覆盖右侧被吞并块 id=8 与 left_id 原有旧行 id=1。
        db.insert(
            "",
            "c",
            make_batch(
                &[7, 8],
                &["t7_v4", "t8_v4_loser"],
                &[br#"{"a": 7}"#, br#"{"a": 8}"#],
                4,
            ),
        )
        .unwrap();
        let old_weaks: Vec<_> = {
            let col = handle.read();
            assert_shared(&col);
            assert_eq!(col.persistent().unwrap().active.read_batches().len(), 2);
            col.persistent()
                .unwrap()
                .active
                .read_batches()
                .iter()
                .map(Arc::downgrade)
                .collect()
        };
        db.insert(
            "",
            "c",
            make_batch(
                &[8, 1],
                &["t8_v5_winner", "t1_v5_winner"],
                &[br#"{"a": 85}"#, br#"{"a": 15}"#],
                5,
            ),
        )
        .unwrap();
        {
            let col = handle.read();
            assert_shared(&col);
            assert_eq!(col.persistent().unwrap().active.read_batches().len(), 1);
            for weak in old_weaks {
                assert!(
                    weak.upgrade().is_none(),
                    "cascaded merged old batch must be dropped immediately"
                );
            }
            assert_eq!(col.count(), 8);
            let got = col
                .get(&[Pk::Int64(1), Pk::Int64(7), Pk::Int64(8)], &["tag".into()])
                .unwrap();
            assert_eq!(got.rows.pks, vec![Pk::Int64(1), Pk::Int64(7), Pk::Int64(8)]);
            let tag_col = got
                .rows
                .fields
                .iter()
                .find(|(name, _)| name == "tag")
                .unwrap();
            assert_eq!(
                tag_col.1,
                ColumnData::VarChar(vec![
                    "t1_v5_winner".into(),
                    "t7_v4".into(),
                    "t8_v5_winner".into(),
                ])
            );
        }
        // 不 flush 直接关闭重开：验证未刷盘活跃 WAL 恢复后共享 Arc，且继续写入触发共享尾合并仍保持 Arc::ptr_eq。
        db.close();
        let reopened_wal = Db::new(
            DataDir::open(root.path()).unwrap(),
            Compute::for_host().unwrap(),
        )
        .unwrap();
        {
            let h = reopened_wal.collection("", "c").unwrap();
            let col = h.read();
            assert_shared(&col);
            assert_eq!(col.count(), 8);
        }
        // 原恢复块为 12 行，先写 6 行（12-6=6 <= 6）直接触发共享尾合并为 18 行，覆盖 id=7 并新增 9..=13。
        reopened_wal
            .insert(
                "",
                "c",
                make_batch(
                    &[7, 9, 10, 11, 12, 13],
                    &["t7_v6", "t9_v6", "t10_v6", "t11_v6", "t12_v6", "t13_v6"],
                    &[br#"{"a": 76}"#.as_slice(); 6],
                    6,
                ),
            )
            .unwrap();
        {
            let h = reopened_wal.collection("", "c").unwrap();
            let col = h.read();
            assert_shared(&col);
            assert_eq!(col.persistent().unwrap().active.read_batches().len(), 1);
            assert_eq!(col.count(), 13);
            let got = col.get(&[Pk::Int64(7)], &["tag".into()]).unwrap();
            assert_eq!(
                got.rows.fields.iter().find(|(n, _)| n == "tag").unwrap().1,
                ColumnData::VarChar(vec!["t7_v6".into()])
            );
        }
        reopened_wal.flush_collection("", "c").unwrap();
        assert_eq!(reopened_wal.collection("", "c").unwrap().read().count(), 13);
        reopened_wal.close();
        let reopened = Db::new(
            DataDir::open(root.path()).unwrap(),
            Compute::for_host().unwrap(),
        )
        .unwrap();
        assert_eq!(reopened.collection("", "c").unwrap().read().count(), 13);
        reopened.close();
    }

    #[test]
    fn partition_key_and_public_append_keep_shared_and_json_normalized_contracts() {
        use crate::{Compute, DataDir, Db};
        let root = tempfile::tempdir().unwrap();
        let db = Db::new(
            DataDir::open(root.path()).unwrap(),
            Compute::for_host().unwrap(),
        )
        .unwrap();
        let mut pk = FieldSchema::new("id", DataType::Int64);
        pk.is_primary = true;
        let mut key = FieldSchema::new("k", DataType::VarChar);
        key.is_partition_key = true;
        let mut vec_f = FieldSchema::new("v", DataType::FloatVector);
        vec_f.dim = Some(2);
        let schema = CollectionSchema {
            fields: vec![pk, key, vec_f, FieldSchema::new("j", DataType::Json)],
            ..Default::default()
        };
        db.create_collection("", "pkc", schema.clone()).unwrap();
        let handle = db.collection("", "pkc").unwrap();
        for batch_i in 0..4_i64 {
            let base = batch_i * 4;
            // 单批写入跨越多个 partition key 桶，验证按桶预构并连续发布后仍与 MemTable 共享 Arc。
            db.insert(
                "",
                "pkc",
                InsertBatch {
                    num_rows: 4,
                    columns: vec![
                        (
                            "id".into(),
                            InputValues::Int(vec![base + 1, base + 2, base + 3, base + 4]),
                        ),
                        (
                            "k".into(),
                            InputValues::Str(vec![
                                "bucket_alpha".into(),
                                "bucket_beta".into(),
                                "bucket_gamma".into(),
                                "bucket_alpha".into(),
                            ]),
                        ),
                        (
                            "v".into(),
                            InputValues::FloatVector {
                                dim: 2,
                                values: vec![1.0, 0.0, 2.0, 0.0, 3.0, 0.0, 4.0, 0.0],
                            },
                        ),
                        (
                            "j".into(),
                            InputValues::Json(vec![
                                br#"{"x": 1}"#.to_vec(),
                                br#"{"x": 2}"#.to_vec(),
                                br#"{"x": 3}"#.to_vec(),
                                br#"{"x": 4}"#.to_vec(),
                            ]),
                        ),
                    ],
                },
            )
            .unwrap();
        }
        {
            let col = handle.read();
            let p = col.persistent().unwrap();
            assert!(p.active.json_normalized());
            let active_chunks: Vec<_> = col
                .chunks
                .values()
                .filter(|c| c.source == p.active.source)
                .collect();
            assert_eq!(active_chunks.len(), p.active.read_batches().len());
            for (chunk, batch) in active_chunks.iter().zip(p.active.read_batches()) {
                assert!(Arc::ptr_eq(&chunk.data.decoded, batch));
            }
            assert_eq!(col.count(), 16);
        }
        db.flush_collection("", "pkc").unwrap();
        assert_eq!(handle.read().count(), 16);
        // 公开的 PersistentCollection::append 写入未规范 JSON 后，json_normalized 必须粘性置 false。
        let dir2 = root.path().join("raw_append");
        std::fs::create_dir_all(&dir2).unwrap();
        let mut persistent = PersistentCollection::new(dir2).unwrap();
        persistent
            .append(
                &schema,
                &[1],
                &[
                    ColumnData::Int64(vec![1]),
                    ColumnData::VarChar(vec!["a".into()]),
                    ColumnData::FloatVector {
                        dim: 2,
                        values: vec![1.0, 0.0].into(),
                    },
                    ColumnData::Json(vec![br#"{"b":   1}"#.to_vec()]),
                ],
                None,
            )
            .unwrap();
        assert!(!persistent.active.json_normalized());
        db.close();
    }

    #[cfg(feature = "fault-injection")]
    #[test]
    fn shared_tail_merge_stays_aligned_after_concurrent_flush_appends_committed_chunks() {
        use crate::{Compute, DataDir, Db};
        use std::sync::mpsc;
        use std::time::Duration;
        let root = tempfile::tempdir().unwrap();
        let db = Arc::new(
            Db::new(
                DataDir::open(root.path()).unwrap(),
                Compute::for_host().unwrap(),
            )
            .unwrap(),
        );
        let mut pk = FieldSchema::new("id", DataType::Int64);
        pk.is_primary = true;
        let mut vec_f = FieldSchema::new("v", DataType::FloatVector);
        vec_f.dim = Some(2);
        db.create_collection(
            "",
            "c",
            CollectionSchema {
                fields: vec![pk, vec_f],
                ..Default::default()
            },
        )
        .unwrap();
        let mk = |ids: &[i64]| InsertBatch {
            num_rows: ids.len(),
            columns: vec![
                ("id".into(), InputValues::Int(ids.to_vec())),
                (
                    "v".into(),
                    InputValues::FloatVector {
                        dim: 2,
                        values: ids.iter().flat_map(|&i| [i as f32, 1.0]).collect(),
                    },
                ),
            ],
        };
        // 第 1 代数据
        db.insert("", "c", mk(&[1, 2])).unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let flusher = Arc::clone(&db);
        let flush_thread = std::thread::spawn(move || {
            crate::storage::runtime::pause_flush_before_commit_once(entered_tx, resume_rx);
            flusher.flush_collection("", "c").unwrap();
        });
        entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        // 代 1 冻结且正在 flush 时，向代 2 写入第 1 批（2 行）。
        db.insert("", "c", mk(&[3, 4])).unwrap();
        // 放行代 1 flush 完成：已提交块被插入到 self.chunks 全局末尾，排在代 2 活跃块之后！
        resume_tx.send(()).unwrap();
        flush_thread.join().unwrap();
        let handle = db.collection("", "c").unwrap();
        {
            let col = handle.read();
            let last = col.chunks.last_key_value().unwrap().1;
            assert_eq!(
                last.generation, 0,
                "committed chunk should be at global tail"
            );
        }
        // 继续向代 2 写入 2 行触发尾合并：按 source 过滤仍命中共享（且覆盖已提交 id=1 与代 2 旧行 id=3）。
        db.insert("", "c", mk(&[1, 3])).unwrap();
        {
            let col = handle.read();
            let p = col.persistent().unwrap();
            let active_chunks: Vec<_> = col
                .chunks
                .values()
                .filter(|c| c.source == p.active.source)
                .collect();
            assert_eq!(active_chunks.len(), 1);
            assert_eq!(p.active.read_batches().len(), 1);
            assert!(Arc::ptr_eq(
                &active_chunks[0].data.decoded,
                &p.active.read_batches()[0]
            ));
            assert_eq!(col.count(), 4);
            let result = col
                .read_snapshot()
                .query("", &["id".into()], Some(10), 0)
                .unwrap();
            assert_eq!(result.rows.pks.len(), 4);
        }
        db.flush_collection("", "c").unwrap();
        assert_eq!(handle.read().count(), 4);

        // 后台 compaction 同样会在 self.chunks 全局末尾追加已提交块：
        // 当前已有 2 个已提交段，再写 1 段凑到 3 段（不足 4 段不触发合并），挂上 BeforeCommit 暂停后再写第 4 段
        // 触发合并；合并暂停期间向当前活跃代写 2 行，放行 compaction 发布后再写 2 行触发尾合并，确认按 source 过滤仍命中共享。
        db.insert("", "c", mk(&[10])).unwrap();
        db.flush_collection("", "c").unwrap();
        db.wait_for_maintenance("", "c", Duration::from_secs(10))
            .unwrap();
        let (c_entered_tx, c_entered_rx) = mpsc::channel();
        let (c_resume_tx, c_resume_rx) = mpsc::channel();
        db.pause_compaction_once(
            crate::maintenance::CompactionPausePoint::BeforeCommit,
            c_entered_tx,
            c_resume_rx,
        );
        db.insert("", "c", mk(&[20])).unwrap();
        db.flush_collection("", "c").unwrap();
        c_entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        // compaction 准备就绪待提交期间，向活跃代写 2 行。
        db.insert("", "c", mk(&[100, 101])).unwrap();
        // 放行 compaction 完成发布：合并出的已提交块排在活跃代块之后。
        c_resume_tx.send(()).unwrap();
        let report = db
            .wait_for_maintenance("", "c", Duration::from_secs(10))
            .unwrap();
        assert!(report.last_input_rows > 0, "expected compaction to run");
        {
            let col = handle.read();
            let last = col.chunks.last_key_value().unwrap().1;
            assert_eq!(
                last.generation, 0,
                "compacted chunk should be at global tail"
            );
        }
        // 继续向同一活跃代写 2 行触发尾合并：仍与 MemTable 共享同一 Arc<DecodedData>。
        db.insert("", "c", mk(&[102, 100])).unwrap();
        {
            let col = handle.read();
            let p = col.persistent().unwrap();
            let active_chunks: Vec<_> = col
                .chunks
                .values()
                .filter(|c| c.source == p.active.source)
                .collect();
            assert_eq!(active_chunks.len(), 1);
            assert_eq!(p.active.read_batches().len(), 1);
            assert!(Arc::ptr_eq(
                &active_chunks[0].data.decoded,
                &p.active.read_batches()[0]
            ));
            assert_eq!(col.count(), 9);
        }
        db.close();
    }
}
