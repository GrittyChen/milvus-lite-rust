//! 把分配器保留的空闲内存交还操作系统：Linux glibc 上调用 `malloc_trim`，其他平台什么都不做。
#![allow(unsafe_code)]

#[cfg(test)]
pub(crate) static RELEASES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
thread_local! {
    static THREAD_RELEASES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn thread_releases() -> usize {
    THREAD_RELEASES.with(std::cell::Cell::get)
}

/// 交还 glibc arena 中的空闲页，调用点包括：
/// - 后台维护每轮结束且队列已空时（不持有任何引擎锁）；
/// - 大批（≥ `FLUSH_WRITE_ROWS` 行）流式 flush 释放 `ArrowWriter` 后、构造提交块前，以及发布释放
///   冻结代 `work` 之后、调度后台维护之前：常规 `Db::flush_handle_with` 已释放 `Collection` 状态读写锁
///   （持 `flush_lock` 及外层数据库级许可），`truncate_collection` 下的 `Db::flush_locked` 复用 B1→B2
///   路径并同时持 `write_gate` 与 `Collection` 状态写锁；
/// - 大批（≥ `FLUSH_WRITE_ROWS` 行）compaction 阶段 B1 写盘释放 `ArrowWriter` 后、阶段 B2 构造
///   提交块前（位于 `Db::compact_transaction` 无锁区段内）；
/// - HNSW 后台建图完成一个实际执行过构建的任务且未停服时（位于 `GraphBuilder::run` 无锁区段内）。
///
/// flush、合并与恢复释放的大块临时内存会留在 glibc 的 arena 里，不交还时百万行服务的 RSS 多出约三分之一，
/// 且 flush 阶段 B1 释放的编码缓冲会与阶段 B2 的 `mmap` 向量缓冲叠加推高 `VmHWM`
/// （[分配器保留内存](../../../docs/testing/allocator-retention.md)、[0051](../../../docs/decisions/0051-flush-peak-memory.md)）。
/// `malloc_trim` 不获取任何 Rust 引擎锁且无回调，不会引入死锁或违背 `lock_order`；它作用于整个进程的堆，
/// 宿主 Python 的空闲块一并交还，trim 期间同一 arena 上的分配会短暂等待。
pub(crate) fn release_free_memory() {
    #[cfg(test)]
    {
        RELEASES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        THREAD_RELEASES.with(|count| count.set(count.get() + 1));
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim 只整理 glibc 自己的空闲块，与其他线程的 malloc / free 由 glibc 按 arena 加锁互斥；
    // 参数 0 表示堆顶不留余量。返回值只表示是否交还了内存，不是错误。
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn release_is_callable_from_any_thread() {
        let blocks: Vec<Vec<u8>> = (0..64).map(|_| vec![1u8; 64 * 1024]).collect();
        drop(blocks);
        std::thread::spawn(super::release_free_memory)
            .join()
            .unwrap();
        super::release_free_memory();
    }
}
