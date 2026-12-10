//! 復原 / 重做歷史。以 `Arc<RgbaImage>` 儲存每個狀態快照，
//! 並以「總位元組上限」與「步數上限」雙重限制記憶體用量。

use image::RgbaImage;
use std::sync::Arc;

#[derive(Clone)]
pub struct Entry {
    pub label: String,
    pub image: Arc<RgbaImage>,
}

pub struct History {
    entries: Vec<Entry>,
    cursor: usize,
    max_bytes: usize,
    max_steps: usize,
}

fn bytes_of(img: &RgbaImage) -> usize {
    img.as_raw().len()
}

impl History {
    pub fn new(max_bytes: usize, max_steps: usize) -> Self {
        Self {
            entries: Vec::new(),
            cursor: 0,
            max_bytes: max_bytes.max(1),
            max_steps: max_steps.max(2),
        }
    }

    /// 清空並以新影像作為起點（例如開啟新檔）。
    pub fn reset(&mut self, label: impl Into<String>, img: RgbaImage) {
        self.entries.clear();
        self.entries.push(Entry {
            label: label.into(),
            image: Arc::new(img),
        });
        self.cursor = 0;
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn current(&self) -> Option<&Arc<RgbaImage>> {
        self.entries.get(self.cursor).map(|e| &e.image)
    }

    /// 第一個（最舊、仍保留的）狀態，用於「對照原圖」。
    pub fn original(&self) -> Option<&Arc<RgbaImage>> {
        self.entries.first().map(|e| &e.image)
    }

    pub fn push(&mut self, label: impl Into<String>, img: RgbaImage) {
        if self.entries.is_empty() {
            self.reset(label, img);
            return;
        }
        // 丟棄重做分支
        self.entries.truncate(self.cursor + 1);
        self.entries.push(Entry {
            label: label.into(),
            image: Arc::new(img),
        });
        self.cursor = self.entries.len() - 1;
        self.enforce_limits();
    }

    fn enforce_limits(&mut self) {
        // 至少保留目前狀態；超量時從最舊的開始移除。
        while self.entries.len() > 1
            && (self.entries.len() > self.max_steps || self.total_bytes() > self.max_bytes)
        {
            self.entries.remove(0);
            self.cursor = self.cursor.saturating_sub(1);
        }
    }

    pub fn total_bytes(&self) -> usize {
        self.entries.iter().map(|e| bytes_of(&e.image)).sum()
    }

    pub fn can_undo(&self) -> bool {
        !self.entries.is_empty() && self.cursor > 0
    }

    pub fn can_redo(&self) -> bool {
        self.cursor + 1 < self.entries.len()
    }

    pub fn undo(&mut self) -> bool {
        if self.can_undo() {
            self.cursor -= 1;
            true
        } else {
            false
        }
    }

    pub fn redo(&mut self) -> bool {
        if self.can_redo() {
            self.cursor += 1;
            true
        } else {
            false
        }
    }

    pub fn jump_to(&mut self, idx: usize) -> bool {
        if idx < self.entries.len() && idx != self.cursor {
            self.cursor = idx;
            true
        } else {
            false
        }
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn labels(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|e| e.label.as_str())
    }

    pub fn set_limits(&mut self, max_bytes: usize, max_steps: usize) {
        self.max_bytes = max_bytes.max(1);
        self.max_steps = max_steps.max(2);
        self.enforce_limits();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn img(v: u8) -> RgbaImage {
        RgbaImage::from_pixel(10, 10, image::Rgba([v, v, v, 255])) // 400 bytes
    }

    #[test]
    fn undo_redo_and_branch_truncation() {
        let mut h = History::new(1 << 20, 50);
        h.reset("open", img(0));
        h.push("a", img(1));
        h.push("b", img(2));
        assert!(h.undo());
        assert_eq!(h.current().unwrap().get_pixel(0, 0)[0], 1);
        h.push("c", img(3)); // 應丟棄 b
        assert!(!h.can_redo());
        assert_eq!(h.labels().collect::<Vec<_>>(), vec!["open", "a", "c"]);
        assert!(h.undo() && h.undo());
        assert!(!h.undo());
        assert!(h.redo());
    }

    #[test]
    fn byte_and_step_limits() {
        let mut h = History::new(400 * 3, 100);
        h.reset("open", img(0));
        for i in 1..10 {
            h.push(format!("s{i}"), img(i));
        }
        assert!(h.total_bytes() <= 1200);
        assert_eq!(h.current().unwrap().get_pixel(0, 0)[0], 9);

        let mut h2 = History::new(usize::MAX, 3);
        h2.reset("open", img(0));
        for i in 1..10 {
            h2.push("x", img(i));
        }
        assert_eq!(h2.labels().count(), 3);
    }

    #[test]
    fn single_huge_image_is_kept() {
        let mut h = History::new(10, 5);
        h.reset("open", img(0));
        h.push("big", img(1));
        assert_eq!(h.labels().count(), 1);
        assert_eq!(h.current().unwrap().get_pixel(0, 0)[0], 1);
    }
}
