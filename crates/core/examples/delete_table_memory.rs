//! 删除记录的组件测量（0057）：引擎内估算的已提交删除表字节（`Visibility::delete_table_stats`），与 1.5.0 的
//! 布局（运行时与可见性各一份逐条插入的 `HashMap<Pk, u64>`）按同一口径对照。口径是哈希表自身的桶数组与控制
//! 字节加上主键字符串的堆空间，不计分配器的块取整；只统计删除表本身，不代表整库 RSS。
//!
//! 用法：`cargo run --release -p milvus-lite-core --example delete_table_memory -- [条数 ...]`，
//! 默认量 10 万、50 万、90 万、99 万、100 万条。
use milvus_lite_core::Pk;
use milvus_lite_core::data::hash_table_bytes;
use milvus_lite_core::storage::visibility::Visibility;
use std::collections::HashMap;

const MIB: f64 = 1024.0 * 1024.0;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn key(varchar: bool, i: usize) -> Result<Pk> {
    Ok(if varchar {
        // 与基准相同的 16 字符主键。
        Pk::VarChar(format!("doc-{i:012}"))
    } else {
        Pk::Int64(i64::try_from(i)?)
    })
}

/// 逐条载入已提交删除（恢复从 delta 文件载入的路径）后引擎估算的字节。
fn current(count: usize, varchar: bool) -> Result<usize> {
    let mut visibility = Visibility::default();
    for i in 0..count {
        visibility.apply_delete(key(varchar, i)?, i as u64 + 1)?;
    }
    let stats = visibility.delete_table_stats();
    assert_eq!(stats.committed_entries, count);
    assert_eq!(stats.pending_entries, 0);
    Ok(stats.committed_bytes)
}

/// 1.5.0 的布局：两份逐条插入的 `HashMap<Pk, u64>`。
fn previous(count: usize, varchar: bool) -> Result<usize> {
    let mut table = HashMap::<Pk, u64>::new();
    for i in 0..count {
        table.insert(key(varchar, i)?, i as u64 + 1);
    }
    let strings: usize = table
        .keys()
        .map(|pk| match pk {
            Pk::VarChar(s) => s.capacity(),
            Pk::Int64(_) => 0,
        })
        .sum();
    Ok(2 * (hash_table_bytes::<Pk, u64>(table.capacity()) + strings))
}

fn main() -> Result<()> {
    let counts: Vec<usize> = std::env::args()
        .skip(1)
        .map(|arg| arg.parse())
        .collect::<std::result::Result<_, _>>()?;
    let counts = if counts.is_empty() {
        vec![100_000, 500_000, 900_000, 990_000, 1_000_000]
    } else {
        counts
    };
    println!("主键\t条数\t1.5.0 两份 MiB\t现在 MiB\t比例");
    for varchar in [false, true] {
        for &count in &counts {
            let old = previous(count, varchar)?;
            let now = current(count, varchar)?;
            println!(
                "{}\t{count}\t{:.1}\t{:.1}\t{:.1}%",
                if varchar { "VARCHAR" } else { "Int64" },
                old as f64 / MIB,
                now as f64 / MIB,
                now as f64 * 100.0 / old as f64,
            );
        }
    }
    Ok(())
}
