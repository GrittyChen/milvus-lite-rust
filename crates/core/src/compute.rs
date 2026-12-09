//! 服务的计算池（[0005](../../../docs/decisions/0005-search-thread-model.md)）：检索在不可变读快照上
//! 把计算拆成叶子任务，在这里并行执行。依赖的是 rayon-core（rayon 的线程池部分，不含并行迭代器）；
//! 它的调用只出现在本 module，其余提交任务的接口由 clippy 禁止。
//!
//! 叶子任务不拿锁、不阻塞，只写自己独占的数据；[`Compute::for_each`] 与 [`Compute::for_each_paced`]
//! 只能从计算池之外的线程（RPC 所在的 tokio 阻塞线程）调用。这样调用线程在 `in_place_scope` 中只等待、不偷其他请求的任务，
//! 也不会接走一个需要锁或阻塞的业务任务。

use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug, thiserror::Error)]
#[error("failed to start the compute pool: {0}")]
pub struct ComputeError(#[source] rayon_core::ThreadPoolBuildError);

#[derive(Debug)]
pub struct Compute {
    pool: rayon_core::ThreadPool,
    /// 正在用本池并行求值的过滤请求数（0045「并发准入」）。
    filters: AtomicUsize,
    /// 正在各自调用线程上串行求值的过滤请求数，按节奏提交时从池内上限中扣除（0046「按节奏提交」）。
    serial_filters: AtomicUsize,
}

/// 计入一个计数的守卫，析构（含 panic 展开）时减回。
pub(crate) struct Counted<'a>(&'a AtomicUsize);

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Compute {
    pub fn new(threads: NonZeroUsize) -> Result<Self, ComputeError> {
        let pool = rayon_core::ThreadPoolBuilder::new()
            .num_threads(threads.get())
            .thread_name(|i| format!("milvus-lite-cpu-{i}"))
            .build()
            .map_err(ComputeError)?;
        Ok(Self {
            pool,
            filters: AtomicUsize::new(0),
            serial_filters: AtomicUsize::new(0),
        })
    }

    /// 线程数取 `available_parallelism`，取不到时为 1（与 rayon 的默认相同）。
    pub fn for_host() -> Result<Self, ComputeError> {
        Self::new(std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN))
    }

    pub fn threads(&self) -> usize {
        self.pool.current_num_threads()
    }

    /// 过滤请求的并行名额：已有 `limit` 个请求在本池上并行求值时返回 `None`，调用方改在自己的线程上串行。
    /// 计算池按到达先后执行叶子，并发的过滤请求把叶子全部压进池里时，检索的叶子排在它们之后；限制同时
    /// 并行的过滤请求数，其余请求像改前一样占用各自的阻塞线程，由操作系统与计算池分享处理器。
    pub(crate) fn admit_filter(&self, limit: usize) -> Option<Counted<'_>> {
        self.filters
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < limit).then_some(n + 1)
            })
            .ok()
            .map(|_| Counted(&self.filters))
    }

    /// 一个过滤请求在自己的调用线程上串行求值期间持有：没取到并行名额、数据量不值得并行、并行失败后
    /// 重跑都算。它们各占一个处理器，按节奏提交的过滤任务相应少占，见 [`for_each_paced`](Self::for_each_paced)。
    pub(crate) fn serial_filter(&self) -> Counted<'_> {
        self.serial_filters.fetch_add(1, Ordering::AcqRel);
        Counted(&self.serial_filters)
    }

    #[cfg(test)]
    pub(crate) fn serial_filter_count(&self) -> usize {
        self.serial_filters.load(Ordering::Acquire)
    }

    /// 对每个元素执行一个叶子任务，全部结束后返回；叶子任务的 panic 在其余任务结束后传回调用方。
    /// 只有一个元素时直接在调用线程上执行。
    pub(crate) fn for_each<T, F>(&self, items: &mut [T], f: F)
    where
        T: Send,
        F: Fn(&mut T) + Sync,
    {
        // 从某个计算池的工作线程调用时，等待期间会偷该池的任务，正是 0005 要避免的优先级反转。
        // current_thread_index 只读线程局部量，不会初始化全局池。
        debug_assert!(
            rayon_core::current_thread_index().is_none(),
            "Compute::for_each must be called from outside any compute pool"
        );
        if let [item] = items {
            f(item);
            return;
        }
        let f = &f;
        self.pool.in_place_scope(|scope| {
            for item in items {
                scope.spawn(move |_| f(item));
            }
        });
    }

    /// 与 [`for_each`](Self::for_each) 的契约相同，但池里同时至多有 `max(1, 线程数 − 串行过滤数)` 个本次
    /// 的任务：调用线程先提交这么多个，每结束一个、重新计算上限后再提交下一个。过滤用这个入口，检索仍
    /// 一次提交（0046「按节奏提交」），由此守住两点：
    /// - 从池外提交的任务进入全局的先进先出队列，一次压进全部任务时，之后到达的检索要排在它们全部之后；
    /// - 串行求值的过滤请求各占一个处理器，池内过滤任务再占满线程数时，可运行的线程多于处理器，检索的
    ///   叶子被操作系统分时拖慢。扣除后，过滤占用的处理器数不超过线程数。
    ///
    /// 不能改由叶子任务结束时在池内提交下一个：池内提交进的是该线程的本地队列，后进先出，会一直先于
    /// 全局队列里的检索执行。
    ///
    /// 在池内调用时，调用线程会 park 住一个工作线程等别的任务结束，单线程的池上直接死锁；这里不像
    /// `for_each` 只是低效，所以发行构建中也检查（只读线程局部量），违反即 panic。
    pub(crate) fn for_each_paced<T, F>(&self, items: &mut [T], f: F)
    where
        T: Send,
        F: Fn(&mut T) + Sync,
    {
        assert!(
            rayon_core::current_thread_index().is_none(),
            "Compute::for_each_paced must be called from outside any compute pool"
        );
        match items {
            [] => return,
            [item] => return f(item),
            _ => {}
        }
        let threads = self.threads();
        let done = AtomicUsize::new(0);
        let caller = std::thread::current();
        let (f, done, caller) = (&f, &done, &caller);
        self.pool.in_place_scope(|scope| {
            for (spawned, item) in items.iter_mut().enumerate() {
                // park 可能无故返回，也可能消费掉先前留下的通知，所以每次醒来都重新比较计数；通知在计数
                // 之后发出，不会丢失。
                // 上限每次重新计算；串行过滤数在等待期间变化，到下一个任务结束时生效。
                while spawned - done.load(Ordering::Acquire)
                    >= threads
                        .saturating_sub(self.serial_filters.load(Ordering::Acquire))
                        .max(1)
                {
                    std::thread::park();
                }
                scope.spawn(move |_| {
                    // 叶子 panic 展开时也要计数并通知，否则调用线程永远等不到空位。
                    let _finished = Finished { done, caller };
                    f(item);
                });
            }
        });
    }
}

/// 按节奏提交的任务结束（含 panic 展开）时计数并唤醒调用线程。`in_place_scope` 等全部任务结束才返回，
/// 所以借用的计数与线程句柄在通知时仍然有效。
struct Finished<'a> {
    done: &'a AtomicUsize,
    caller: &'a std::thread::Thread,
}

impl Drop for Finished<'_> {
    fn drop(&mut self) {
        self.done.fetch_add(1, Ordering::Release);
        self.caller.unpark();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compute(threads: usize) -> Compute {
        Compute::new(NonZeroUsize::new(threads).unwrap()).unwrap()
    }

    #[test]
    fn runs_every_item_once() {
        let c = compute(3);
        let mut items: Vec<u32> = (0..100).collect();
        c.for_each(&mut items, |x| *x += 1000);
        assert_eq!(items, (1000..1100).collect::<Vec<_>>());
        let mut one = [7];
        c.for_each(&mut one, |x| *x *= 2);
        assert_eq!(one, [14]);
    }

    #[test]
    fn paced_runs_every_item_once() {
        for threads in [1, 2, 3] {
            let c = compute(threads);
            let mut items: Vec<u32> = (0..200).collect();
            c.for_each_paced(&mut items, |x| *x += 1000);
            assert_eq!(items, (1000..1200).collect::<Vec<_>>());
        }
        let c = compute(2);
        let mut one = [7];
        c.for_each_paced(&mut one, |x| *x *= 2);
        assert_eq!(one, [14]);
        let mut none: [u32; 0] = [];
        c.for_each_paced(&mut none, |_| unreachable!());
    }

    /// 按节奏提交的长任务进行中，另一个线程一次提交的任务不必等它的全部任务结束：返回时它至多又完成了
    /// 正在执行与等待提交的那几个。一次压进全部任务（`for_each`）时，这里实测为 39 个。
    #[test]
    fn paced_work_lets_later_submissions_through() {
        let c = compute(2);
        let finished = AtomicUsize::new(0);
        let seen = std::thread::scope(|s| {
            s.spawn(|| {
                let mut slow: Vec<u32> = (0..40).collect();
                c.for_each_paced(&mut slow, |_| {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    finished.fetch_add(1, Ordering::SeqCst);
                });
            });
            while finished.load(Ordering::SeqCst) < 4 {
                std::thread::yield_now();
            }
            let mut quick = [0u32; 4];
            c.for_each(&mut quick, |x| *x = 1);
            assert_eq!(quick, [1; 4]);
            finished.load(Ordering::SeqCst)
        });
        assert!(seen <= 20, "{seen} of 40 slow tasks finished first");
    }

    /// 串行过滤扣除池内上限：3 个线程、2 个串行过滤时同时只执行 1 个任务，归还后又能同时执行多个。
    #[test]
    fn serial_filters_reduce_the_paced_limit() {
        let c = compute(3);
        let peak = |c: &Compute| {
            let (running, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
            let mut items = [0u32; 60];
            c.for_each_paced(&mut items, |_| {
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(1));
                running.fetch_sub(1, Ordering::SeqCst);
            });
            peak.load(Ordering::SeqCst)
        };
        // 各任务等到有两个同时在执行（至多等 10 s），上限允许时必然等到，不依赖睡眠的重叠。
        let overlaps = |c: &Compute| {
            let entered = AtomicUsize::new(0);
            let mut items = [false; 2];
            c.for_each_paced(&mut items, |seen| {
                entered.fetch_add(1, Ordering::SeqCst);
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while entered.load(Ordering::SeqCst) < 2 && std::time::Instant::now() < deadline {
                    std::thread::yield_now();
                }
                *seen = entered.load(Ordering::SeqCst) >= 2;
            });
            items == [true; 2]
        };
        {
            let _a = c.serial_filter();
            let _b = c.serial_filter();
            assert_eq!(peak(&c), 1);
            let _more = [c.serial_filter(), c.serial_filter()];
            assert_eq!(peak(&c), 1, "the limit never drops below one");
        }
        assert_eq!(c.serial_filters.load(Ordering::SeqCst), 0);
        assert!(overlaps(&c));
    }

    #[test]
    fn a_panic_in_a_paced_leaf_reaches_the_caller_after_the_rest() {
        let c = compute(2);
        let ran = AtomicUsize::new(0);
        let mut items: Vec<u32> = (0..50).collect();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            c.for_each_paced(&mut items, |x| {
                ran.fetch_add(1, Ordering::SeqCst);
                if *x == 3 {
                    panic!("leaf 3");
                }
            })
        }));
        assert_eq!(r.unwrap_err().downcast_ref::<&str>(), Some(&"leaf 3"));
        assert_eq!(ran.load(Ordering::SeqCst), 50);
        let mut again = [1, 2, 3];
        c.for_each_paced(&mut again, |x| *x += 1);
        assert_eq!(again, [2, 3, 4]);
    }

    #[test]
    fn filter_admissions_are_capped_and_returned_on_drop() {
        let c = compute(2);
        let a = c.admit_filter(2).unwrap();
        let b = c.admit_filter(2).unwrap();
        assert!(c.admit_filter(2).is_none());
        assert!(c.admit_filter(3).is_some());
        drop(a);
        let again = c.admit_filter(2).unwrap();
        assert!(c.admit_filter(2).is_none());
        drop(b);
        drop(again);
        assert!(c.admit_filter(0).is_none());
        // panic 展开时归还名额。
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = c.admit_filter(1).unwrap();
            panic!("filter");
        }));
        assert!(r.is_err());
        assert!(c.admit_filter(1).is_some());
    }

    #[test]
    fn a_panic_in_a_leaf_reaches_the_caller_and_the_pool_stays_usable() {
        let c = compute(2);
        let mut items: Vec<u32> = (0..50).collect();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            c.for_each(&mut items, |x| {
                if *x == 17 {
                    panic!("leaf 17");
                }
                *x += 1;
            })
        }));
        let payload = r.unwrap_err();
        assert_eq!(payload.downcast_ref::<&str>(), Some(&"leaf 17"));
        let mut again = [1, 2, 3];
        c.for_each(&mut again, |x| *x += 1);
        assert_eq!(again, [2, 3, 4]);
    }
}
