//! 稠密向量与范数的共享只读视图。
//!
//! 已提交源的向量按源连续存放，同源各块只持有其中一段（0047「同源向量连续存放」）：图上的束搜索按邻居
//! 随机读取向量，整源一段连续内存时页表项最少。视图只读，不交出内部的 `&mut Vec`，否则调用方追加后
//! 视图记的长度会与缓冲区失步；写入只有追加一种，共享时先复制自己那一段。

use std::fmt;
use std::ops::{Deref, Range};
use std::sync::Arc;

/// `Arc<Vec<f32>>` 中的一段。克隆只增加共享计数。
#[derive(Clone, Default)]
pub struct FloatBuf {
    buf: Arc<Vec<f32>>,
    start: usize,
    len: usize,
}

impl FloatBuf {
    pub fn as_slice(&self) -> &[f32] {
        &self.buf[self.start..self.start + self.len]
    }

    /// 追加到视图末尾。视图独占且覆盖整个缓冲区时原地追加（逐行拼装每行都走这里）；否则按合并后的
    /// 长度一次预留、复制自己那一段再追加，此后独占新缓冲区，其他持有者不受影响。
    pub fn extend_from_slice(&mut self, more: &[f32]) {
        if self.start == 0
            && self.len == self.buf.len()
            && let Some(own) = Arc::get_mut(&mut self.buf)
        {
            own.extend_from_slice(more);
            self.len = own.len();
            return;
        }
        let mut own = Vec::with_capacity(self.len + more.len());
        own.extend_from_slice(self.as_slice());
        own.extend_from_slice(more);
        *self = own.into();
    }

    pub fn to_vec(&self) -> Vec<f32> {
        self.as_slice().to_vec()
    }

    /// 本视图中 `range` 一段的视图，共享同一缓冲区。`range` 由调用方按已核对的行数算出。
    pub(crate) fn slice(&self, range: Range<usize>) -> Self {
        assert!(
            range.start <= range.end && range.end <= self.len,
            "view range {range:?} outside a view of {} values",
            self.len
        );
        Self {
            buf: Arc::clone(&self.buf),
            start: self.start + range.start,
            len: range.end - range.start,
        }
    }

    /// 是否与 `other` 属于同一缓冲区。
    pub(crate) fn same_buffer(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.buf, &other.buf)
    }

    /// 视图在缓冲区内的起点。
    pub(crate) fn offset(&self) -> usize {
        self.start
    }

    /// 整个缓冲区的视图。
    pub(crate) fn whole(&self) -> Self {
        Self {
            buf: Arc::clone(&self.buf),
            start: 0,
            len: self.buf.len(),
        }
    }

    #[cfg(test)]
    pub(crate) fn weak(&self) -> std::sync::Weak<Vec<f32>> {
        Arc::downgrade(&self.buf)
    }
}

impl From<Vec<f32>> for FloatBuf {
    fn from(values: Vec<f32>) -> Self {
        let len = values.len();
        Self {
            buf: Arc::new(values),
            start: 0,
            len,
        }
    }
}

impl Deref for FloatBuf {
    type Target = [f32];

    fn deref(&self) -> &[f32] {
        self.as_slice()
    }
}

impl PartialEq for FloatBuf {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl fmt::Debug for FloatBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FloatBuf(len={})", self.len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_whole_view_appends_in_place() {
        let mut buf = FloatBuf::from(Vec::with_capacity(8));
        buf.extend_from_slice(&[1.0, 2.0]);
        let before = buf.as_slice().as_ptr();
        buf.extend_from_slice(&[3.0]);
        assert_eq!(buf.as_slice().as_ptr(), before);
        assert_eq!(&*buf, &[1.0, 2.0, 3.0]);
        assert_eq!(buf.offset(), 0);
    }

    #[test]
    fn shared_or_partial_view_copies_before_append() {
        let whole = FloatBuf::from(vec![1.0, 2.0, 3.0, 4.0]);
        let mut shared = whole.clone();
        shared.extend_from_slice(&[5.0]);
        assert_eq!(&*whole, &[1.0, 2.0, 3.0, 4.0]);
        assert_eq!(&*shared, &[1.0, 2.0, 3.0, 4.0, 5.0]);
        assert!(!shared.same_buffer(&whole));

        let mut part = whole.slice(1..3);
        assert!(part.same_buffer(&whole));
        assert_eq!(part.offset(), 1);
        let weak = whole.weak();
        drop(whole);
        // 只是一段视图：即使已是唯一持有者，追加也不能写进缓冲区后面的值。
        part.extend_from_slice(&[9.0]);
        assert_eq!(&*part, &[2.0, 3.0, 9.0]);
        assert!(weak.upgrade().is_none());

        // 从缓冲区开头起的一段同样如此：起点为 0 并不等于覆盖整个缓冲区。
        let whole = FloatBuf::from(vec![1.0, 2.0, 3.0, 4.0]);
        let mut head = whole.slice(0..2);
        drop(whole);
        head.extend_from_slice(&[9.0]);
        assert_eq!(&*head, &[1.0, 2.0, 9.0]);
    }

    #[test]
    fn views_share_compare_by_value_and_debug_prints_length() {
        let whole = FloatBuf::from(vec![1.0, 2.0, 3.0, 4.0]);
        let left = whole.slice(0..2);
        let right = whole.slice(2..4);
        assert!(left.same_buffer(&right));
        assert_eq!(right.offset(), 2);
        assert_eq!(right.whole(), whole);
        assert_eq!(left, FloatBuf::from(vec![1.0, 2.0]));
        assert_eq!(right.to_vec(), vec![3.0, 4.0]);
        assert_eq!(format!("{right:?}"), "FloatBuf(len=2)");
        let weak = whole.weak();
        drop(whole);
        drop(left);
        assert!(weak.upgrade().is_some());
        drop(right);
        assert!(weak.upgrade().is_none());
    }
}
