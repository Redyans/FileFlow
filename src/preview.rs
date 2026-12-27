//! Only interactive previews have a feed. The UI copies visible rows under a short
//! lock. Approved transfers and conflicts always come from the authoritative plan.
use crate::Control;
use std::{
    collections::{hash_map::Entry, HashMap},
    num::NonZeroU32,
    sync::{Arc, Mutex},
};

#[cfg(test)]
const LIVE_ROWS: usize = 2048;
const EXTRA_ROWS: usize = 200_000;
const EXTRA_BYTES: usize = 32 * 1024 * 1024;
const TAB_LIMIT: usize = 200_000;
const TAB_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const COMPARE: &str = "比较差异";
pub(crate) const EMPTY: &str = "空文件不支持";
pub(crate) const LOCK: &str = "排除锁文件";
pub(crate) const PROTECTED: &str = "保护目标";
#[derive(Default, Clone, Copy)]
pub(crate) struct Counts {
    pub native: bool,
    pub source: usize,
    pub target: usize,
    pub compared: usize,
    pub changes: usize,
    pub conflicts: usize,
    pub same: usize,
    pub skipped: usize,
    pub locks: usize,
    pub empty: usize,
}

pub(crate) struct Row {
    pub name: Box<str>,
    pub bytes: u64,
    pub action: &'static str,
    pub stage: &'static str,
}

// A path can be compared, queued and completed. Share a single case-folded
// key across those three tabs. Slots are one-based and bounded by TAB_LIMIT.
type Slot = Option<NonZeroU32>;
const COMPARED: usize = 0;
const PENDING: usize = 1;
const COMPLETED: usize = 2;

#[derive(Default)]
pub(crate) struct TabRows {
    rows: Vec<Arc<Row>>,
    used: usize,
    omitted: usize,
}
impl TabRows {
    /// Scanning reports each path once in normal operation. Keep that hot path
    /// append-only so a large directory does not allocate a case-folded key and
    /// touch a hash table for every entry. Comparison and transfer tabs still
    /// use `upsert` because a path can change state several times.
    fn append(&mut self, row: &Arc<Row>) -> Slot {
        let cost = row.name.len() + row.action.len() + 128;
        if self.rows.len() >= TAB_LIMIT || self.used.saturating_add(cost) > TAB_BYTES {
            self.omitted = self.omitted.saturating_add(1);
            return None;
        }
        self.rows.push(row.clone());
        self.used = self.used.saturating_add(cost);
        NonZeroU32::new(self.rows.len() as u32)
    }

    fn upsert(&mut self, slot: &mut Slot, row: &Arc<Row>) {
        if let Some(pos) = *slot {
            self.rows[pos.get() as usize - 1] = row.clone();
        } else {
            *slot = self.append(row);
        }
    }
    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }
    pub(crate) fn omitted(&self) -> usize {
        self.omitted
    }
    pub(crate) fn get(&self, index: usize) -> Option<&Arc<Row>> {
        self.rows.get(index)
    }
}

fn transfer_action(action: &str) -> bool {
    action.starts_with("上传")
        || action.starts_with("下载")
        || action.starts_with("隔离")
        || action.starts_with("移入隔离")
        || action.starts_with("替换")
        || matches!(action, "传到目标" | "传回源端")
        || action.starts_with("复制")
}

#[derive(Default)]
pub(crate) struct Details {
    pub rows: Vec<Arc<Row>>,
    pub counts: Counts,
    pub omitted: usize,
    used: usize,
}

#[derive(Default)]
pub(crate) struct Feed {
    pub stage: &'static str,
    pub hint: String,
    #[cfg(test)]
    pub recent: std::collections::VecDeque<Arc<Row>>,
    pub details: Details,
    pub tabs: [TabRows; 4],
    positions: HashMap<String, [Slot; 3]>,
}

impl Feed {
    fn remove_slot(&mut self, sheet: usize, slot: Slot) {
        let Some(pos) = slot else { return };
        let i = pos.get() as usize - 1;
        let tab = &mut self.tabs[sheet + 1];
        let old = tab.rows.swap_remove(i);
        tab.used = tab
            .used
            .saturating_sub(old.name.len() + old.action.len() + 128);
        if let Some(moved) = tab.rows.get(i) {
            self.positions.get_mut(&moved.name.to_uppercase()).unwrap()[sheet] = slot;
        }
    }

    fn hide_equal(&mut self, name: &str) {
        if self.tabs[1].len() == 0 && self.tabs[2].len() == 0 {
            return;
        }
        if let Entry::Occupied(mut entry) = self.positions.entry(name.to_uppercase()) {
            let slots = entry.get_mut();
            let compared = slots[COMPARED].take();
            let pending = slots[PENDING].take();
            if slots[COMPLETED].is_none() {
                entry.remove();
            }
            self.remove_slot(COMPARED, compared);
            self.remove_slot(PENDING, pending);
        }
    }

    fn update_tabs(&mut self, row: &Arc<Row>, key: Option<String>) {
        let Some(key) = key else {
            if matches!(
                row.stage,
                "扫描本地" | "扫描云端" | "扫描源目录" | "扫描目标目录"
            ) {
                self.tabs[0].append(row);
            }
            return;
        };
        let mut entry = match self.positions.entry(key) {
            Entry::Occupied(e) => e,
            Entry::Vacant(e) => e.insert_entry([None; 3]),
        };
        let slots = entry.get_mut();
        let mut remove = None;
        if row.stage == "传输" {
            if row.action == "已完成" {
                remove = slots[PENDING].take();
                self.tabs[3].upsert(&mut slots[COMPLETED], row);
            } else if row.action == "失败" {
                self.tabs[2].upsert(&mut slots[PENDING], row);
            }
        } else {
            self.tabs[1].upsert(&mut slots[COMPARED], row);
            if transfer_action(row.action) {
                self.tabs[2].upsert(&mut slots[PENDING], row);
            }
        }
        // Rows rejected by the display budget must not grow the index.
        if *slots == [None; 3] {
            entry.remove();
        }
        self.remove_slot(PENDING, remove);
    }
}

fn stage_name(s: &str) -> &'static str {
    match s {
        "扫描源目录" => "扫描源目录",
        "扫描目标目录" => "扫描目标目录",
        "扫描本地" => "扫描本地",
        "扫描云端" => "扫描云端",
        "初步比较" => "初步比较",
        COMPARE => COMPARE,
        "核对账号" => "核对账号",
        "传输" => "传输",
        _ => "准备预览",
    }
}

impl Control {
    pub(crate) fn enable_preview(&self) {
        self.preview.get_or_init(|| Mutex::new(Feed::default()));
    }
    pub(crate) fn preview_stage(&self, stage: &str, hint: &str) {
        if let Some(feed) = self.preview.get() {
            let mut feed = feed.lock().unwrap_or_else(|e| e.into_inner());
            feed.stage = stage_name(stage);
            feed.hint.clear();
            feed.hint.push_str(hint);
        }
    }
    pub(crate) fn preview_file(&self, stage: &str, name: &str, size: u64, action: &'static str) {
        let Some(feed) = self.preview.get() else {
            return;
        };
        let stage = stage_name(stage);
        let equal = matches!(stage, COMPARE | "初步比较") && matches!(action, "一致" | "初步·一致");
        let key =
            (!equal && matches!(stage, COMPARE | "初步比较" | "传输")).then(|| name.to_uppercase());
        // Tests also record equal events to check the order of reports.
        let row = (!equal || cfg!(test)).then(|| {
            Arc::new(Row {
                stage,
                action,
                name: Box::from(name),
                bytes: size,
            })
        });
        let mut feed = feed.lock().unwrap_or_else(|e| e.into_inner());
        feed.stage = stage;
        #[cfg(test)]
        {
            if feed.recent.len() == LIVE_ROWS {
                feed.recent.pop_front();
            }
            feed.recent.push_back(row.as_ref().unwrap().clone());
        }
        // Equal files only need counters, unless they replace an earlier candidate.
        if equal {
            feed.hide_equal(name);
            if stage == COMPARE && action == "一致" {
                feed.details.counts.compared += 1;
                feed.details.counts.same += 1;
            }
            return;
        }
        let Some(row) = row else { return };
        feed.update_tabs(&row, key);
        let d = &mut feed.details;
        let n = &mut d.counts;
        n.native |= matches!(stage, "扫描本地" | "扫描云端");
        match stage {
            "扫描本地" | "扫描源目录" => n.source += 1,
            "扫描云端" | "扫描目标目录" => n.target += 1,
            COMPARE if !action.starts_with("初步·") => n.compared += 1,
            _ => {}
        }
        match action {
            "已扫描" | "待云端核对" | "待云端清单" | "待校验" | "待比较" => {
                return
            }
            v if v.starts_with("初步·") => return,
            "冲突" => {
                n.conflicts += 1;
                return;
            }
            LOCK => n.locks += 1,
            EMPTY => n.empty += 1,
            "跳过" | PROTECTED | "仅目标端" | "已过滤" => n.skipped += 1,
            _ => {
                n.changes += 1;
                return;
            }
        }
        // Only non-actions need extra storage after completion. Reserve space
        // for unsupported items even when a large unchanged tree precedes them.
        let cost = name.len() + action.len() + 128;
        let (limit, budget) = if matches!(action, LOCK | EMPTY | PROTECTED) {
            (EXTRA_ROWS, EXTRA_BYTES)
        } else {
            (EXTRA_ROWS - 4096, EXTRA_BYTES - 1024 * 1024)
        };
        if d.rows.len() < limit && d.used + cost <= budget {
            d.rows.push(row);
            d.used += cost;
        } else {
            d.omitted += 1;
        }
    }
    pub(crate) fn transfer_event(&self, name: &str, size: u64, action: &'static str) {
        let Some(feed) = self.preview.get() else {
            return;
        };
        let row = Arc::new(Row {
            stage: "传输",
            action,
            name: Box::from(name),
            bytes: size,
        });
        let key = name.to_uppercase();
        let mut feed = feed.lock().unwrap_or_else(|e| e.into_inner());
        feed.stage = row.stage;
        feed.update_tabs(&row, Some(key));
    }
    pub(crate) fn take_details(&self) -> Details {
        self.preview
            .get()
            .map(|m| std::mem::take(&mut m.lock().unwrap_or_else(|e| e.into_inner()).details))
            .unwrap_or_default()
    }
    #[cfg(test)]
    pub(crate) fn preview_rows(&self) -> Vec<(String, String, u64, String)> {
        self.preview
            .get()
            .map(|m| {
                m.lock()
                    .unwrap()
                    .recent
                    .iter()
                    .map(|r| {
                        (
                            r.stage.to_owned(),
                            r.name.to_string(),
                            r.bytes,
                            r.action.to_owned(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn large_preview_keeps_recent_activity_and_bounds_secondary_rows() {
        let c = Control::default();
        c.preview_file(COMPARE, "ignored", 42, "一致");
        assert!(c.preview.get().is_none());
        c.enable_preview();
        for i in 0..210_000 {
            c.preview_file(COMPARE, "材质/stone.png", i, "一致");
        }
        c.preview_file(COMPARE, "a.txt", 0, EMPTY);
        let rows = c.preview_rows();
        assert_eq!(rows.len(), LIVE_ROWS);
        assert_eq!(rows.last().unwrap().3, EMPTY);
        let details = c.take_details();
        assert!(details.used <= EXTRA_BYTES);
        assert_eq!(details.counts.same, 210_000);
        assert_eq!(details.rows.len(), 1);
        assert_eq!(details.omitted, 0);
        assert_eq!(details.rows.last().unwrap().action, EMPTY);
        for i in 0..210_000 {
            c.preview_file(COMPARE, "跳过.txt", i, "跳过");
        }
        let skipped = c.take_details();
        assert_eq!(skipped.rows.len() + skipped.omitted, 210_000);
        assert!(skipped.used <= EXTRA_BYTES && skipped.omitted > 0);
    }

    #[test]
    fn compared_tab_hides_equal_rows_but_keeps_differences() {
        let c = Control::default();
        c.enable_preview();
        c.preview_file(COMPARE, "same.txt", 3, "一致");
        c.preview_file(COMPARE, "changed.txt", 4, "上传");
        c.preview_file(COMPARE, "changed.txt", 4, "一致");
        let feed = c.preview.get().unwrap().lock().unwrap();
        assert_eq!(feed.details.counts.compared, 3);
        assert_eq!(feed.tabs[1].len(), 0);
        assert_eq!(feed.tabs[2].len(), 0);
    }
    #[test]
    fn pending_tab_includes_forward_and_reverse_replacements() {
        let c = Control::default();
        c.enable_preview();
        for label in ["替换目标", "替换源文件", "传到目标", "传回源端"] {
            c.preview_file(COMPARE, label, 3, label);
        }
        let feed = c.preview.get().unwrap().lock().unwrap();
        assert_eq!(feed.tabs[2].len(), 4);
    }

    #[test]
    fn resource_tabs_keep_scanned_compared_pending_and_completed_rows() {
        let c = Control::default();
        c.enable_preview();
        c.preview_file("扫描本地", "资料/a.txt", 3, "初步·上传候选");
        c.preview_file(COMPARE, "资料/a.txt", 3, "上传");
        c.begin_action("资料/a.txt", 3, "上传");
        c.add(3);
        c.done();
        let feed = c.preview.get().unwrap().lock().unwrap();
        assert!(feed.details.counts.native);
        assert_eq!(feed.details.counts.source, 1);
        assert_eq!(feed.details.counts.compared, 1);
        assert_eq!(feed.details.counts.changes, 1);
        assert_eq!(feed.tabs[0].len(), 1);
        assert_eq!(feed.tabs[1].len(), 1);
        assert_eq!(feed.tabs[2].len(), 0);
        assert_eq!(feed.tabs[3].len(), 1);
        assert_eq!(feed.tabs[3].get(0).unwrap().name.as_ref(), "资料/a.txt");
    }

    #[test]
    fn local_upload_candidates_count_as_scanned_but_not_as_final_changes() {
        let c = Control::default();
        c.enable_preview();
        c.preview_file("扫描本地", "a.txt", 1, "初步·上传候选");
        c.preview_file("扫描本地", "b.txt", 0, "初步·空文件不支持");
        c.preview_file("扫描云端", "a.txt", 1, "待比较");
        c.preview_file("初步比较", "a.txt", 1, "初步·已完成校验");
        let counts = c.take_details().counts;
        assert!(counts.native);
        assert_eq!((counts.source, counts.target), (2, 1));
        assert_eq!((counts.compared, counts.changes, counts.empty), (0, 0, 0));
    }

    #[test]
    fn shared_path_index_handles_resolved_rows_retries_and_out_of_order_completion() {
        let c = Control::default();
        c.enable_preview();
        for name in ["甲/a", "乙/b", "丙/c", "丁/d"] {
            c.preview_file("初步比较", name, 0, "初步·正在核验");
            c.preview_file(COMPARE, name, 1, "上传");
        }
        {
            let feed = c.preview.get().unwrap().lock().unwrap();
            assert_eq!(feed.positions.len(), 4);
            assert!(Arc::ptr_eq(
                feed.tabs[1].get(0).unwrap(),
                feed.tabs[2].get(0).unwrap()
            ));
        }
        c.transfer_event("乙/B", 1, "已完成");
        c.preview_file(COMPARE, "甲/A", 1, "一致");
        c.transfer_event("丙/C", 1, "失败");
        c.transfer_event("丁/D", 2, "已完成");
        c.transfer_event("乙/b", 3, "已完成");
        let feed = c.preview.get().unwrap().lock().unwrap();
        assert_eq!(feed.positions.len(), 3);
        assert_eq!(feed.tabs[1].len(), 3);
        assert_eq!(feed.tabs[2].len(), 1);
        assert_eq!(feed.tabs[2].get(0).unwrap().action, "失败");
        assert_eq!(feed.tabs[2].get(0).unwrap().name.as_ref(), "丙/C");
        assert_eq!(feed.tabs[3].len(), 2);
        assert_eq!(feed.tabs[3].get(0).unwrap().bytes, 3);
        for (key, slots) in &feed.positions {
            for (sheet, slot) in slots.iter().enumerate() {
                if let Some(pos) = slot {
                    let row = feed.tabs[1 + sheet].get(pos.get() as usize - 1).unwrap();
                    assert_eq!(row.name.to_uppercase(), *key);
                }
            }
        }
    }

    #[test]
    fn rows_over_both_budgets_do_not_retain_path_keys() {
        let mut feed = Feed::default();
        feed.tabs[1].used = TAB_BYTES;
        feed.tabs[2].used = TAB_BYTES;
        let row = Arc::new(Row {
            stage: COMPARE,
            name: "文件".into(),
            bytes: 1,
            action: "复制到目标",
        });
        feed.update_tabs(&row, Some(row.name.to_uppercase()));
        assert_eq!(feed.tabs[1].omitted(), 1);
        assert_eq!(feed.tabs[2].omitted(), 1);
        assert!(feed.positions.is_empty());
    }
}
