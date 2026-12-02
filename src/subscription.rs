//! 订阅页：管理多个 Clash 订阅链接/脚本，展示各自的流量信息。

use crate::app::{App, SUBSCRIPTION_PAGE};
use crate::extras::{setting_row, settings_card, settings_label};
use crate::paint::{Card, H};
use crate::theme::{self, W};
use base64::Engine;
use eframe::egui::{self, Color32};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

/// 流量自动刷新间隔：5 分钟。
const AUTO_REFRESH_SECS: f64 = 300.0;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Item {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub url: String,
    pub source: String,
    pub upload: u64,
    pub download: u64,
    pub total: u64,
    pub expire: u64,
    #[serde(default)]
    pub reset: u64,
    #[serde(default)]
    pub reset_day: u8,
    pub updated: u64,
    pub error: String,
}

impl Item {
    fn used(&self) -> u64 { self.upload.saturating_add(self.download) }
    fn percent(&self) -> Option<f32> { (self.total > 0).then(|| self.used() as f32 * 100.0 / self.total as f32) }
    fn remaining(&self) -> Option<u64> { (self.total > 0).then(|| self.total.saturating_sub(self.used())) }
    fn is_verge(&self) -> bool { self.kind == "verge" }
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    items: Vec<Item>,
    names: HashMap<String, String>,
    hidden: HashSet<String>,
    selected: String,
}

pub(crate) struct State {
    items: Vec<Item>,
    selected: String,
    names: HashMap<String, String>,
    hidden: HashSet<String>,
    expanded: HashSet<String>,
    pub link: String,
    pub script: String,
    pub note: String,
    pending: HashSet<String>,
    tx: Sender<(String, Result<Fetched, String>)>,
    rx: Receiver<(String, Result<Fetched, String>)>,
    path: Option<PathBuf>,
    loading: bool,
    active: Option<Active>,
    failed: bool,
    succeeded: bool,
    batch_error: String,
    next_auto: f64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Active { Refresh, Fetch, Auto }

struct Fetched {
    name: Option<String>,
    upload: u64,
    download: u64,
    total: u64,
    expire: u64,
    reset: u64,
    reset_day: u8,
}

impl State {
    pub(crate) fn load() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        if cfg!(test) {
            return Self { items: Vec::new(), selected: String::new(), names: HashMap::new(), hidden: HashSet::new(), expanded: HashSet::new(), link: String::new(), script: String::new(), note: String::new(), pending: HashSet::new(), tx, rx, path: None, loading: false, active: None, failed: false, succeeded: false, batch_error: String::new(), next_auto: 0.0 };
        }
        let path = crate::model::config_dir().join("subscriptions.json");
        let saved: Saved = std::fs::read(&path).ok().and_then(|raw| serde_json::from_slice(&raw).ok()).unwrap_or_default();
        let mut state = Self {
            items: saved.items,
            selected: saved.selected,
            names: saved.names,
            hidden: saved.hidden,
            expanded: HashSet::new(),
            link: String::new(),
            script: String::new(),
            note: String::new(),
            pending: HashSet::new(),
            tx,
            rx,
            path: Some(path),
            loading: false,
            active: None,
            failed: false,
            succeeded: false,
            batch_error: String::new(),
            next_auto: 0.0,
        };
        for item in &mut state.items {
            if let Some(name) = state.names.get(&item.id) { item.name = name.clone(); }
        }
        state.dedupe();
        state.ensure_selected();
        state
    }

    fn ensure_selected(&mut self) {
        if !self.items.iter().any(|item| item.id == self.selected) {
            self.selected = self.items.first().map(|item| item.id.clone()).unwrap_or_default();
        }
    }

    fn prefer_link_selected(&mut self) {
        // 仅当当前 Clash 快照与某条导入链接同源时，切到导入链接；不同订阅保留各自选中项。
        let selected = self.items.iter().find(|item| item.id == self.selected).cloned();
        if let Some(verge) = selected.filter(|item| item.is_verge()) {
            if let Some(link) = self.items.iter().find(|item| item.kind == "link" && !verge.source.is_empty() && item.source.eq_ignore_ascii_case(&verge.source)) {
                self.selected = link.id.clone();
            }
        }
        self.ensure_selected();
    }

    fn merge_verge(&mut self) {
        self.merge_items(verge_items());
    }

    /// 把 Clash 快照合并进列表：**只按 id 判断是否已存在**。
    fn merge_items(&mut self, incoming: Vec<Item>) {
        for mut item in incoming {
            if self.hidden.contains(&item.id) { continue; }
            if let Some(name) = self.names.get(&item.id) { item.name = name.clone(); }
            if let Some(existing) = self.items.iter_mut().find(|existing| existing.id == item.id) {
                existing.upload = item.upload;
                existing.download = item.download;
                existing.total = item.total;
                existing.expire = item.expire;
                existing.updated = item.updated;
                existing.name = item.name;
                existing.source = item.source;
            } else {
                // 只按 id 判断是否已存在。以前还会"名字已存在就跳过"，
                // 于是两个订阅商名字相同（或都叫「Clash 订阅」）时，后一个永远同步不进来。
                self.items.push(item);
            }
        }
    }

    fn save(&mut self) {
        let Some(path) = &self.path else { return; };
        let saved = Saved {
            items: self.items.clone(),
            names: self.names.clone(),
            hidden: self.hidden.clone(),
            selected: self.selected.clone(),
        };
        let Ok(raw) = serde_json::to_vec(&saved) else { self.note = "订阅记录保存失败".into(); return; };
        if crate::model::atomic_write(path, &raw).is_err() { self.note = "订阅记录保存失败，请检查数据目录权限".into(); }
    }

    /// 每 5 分钟自动刷新一次已加入链接；只在没有其它请求时执行。
    pub(crate) fn tick(&mut self, now: f64) {
        if self.next_auto <= 0.0 { self.next_auto = now + AUTO_REFRESH_SECS; return; }
        if now < self.next_auto { return; }
        self.next_auto = now + AUTO_REFRESH_SECS;
        let blocked = if self.loading || self.active.is_some() { "上一轮请求还没结束" } else if !self.has_refreshable() { "没有可刷新的订阅" } else { "" };
        if !blocked.is_empty() { diag(&format!("t={now:.1} 自动刷新跳过：{blocked}")); return; }
        diag(&format!("t={now:.1} 自动刷新开始"));
        self.refresh(true);
    }

    /// 是否存在可刷新的条目：手动链接要有地址；Clash 快照的地址在 `profiles.yaml` 里，
    /// 刷新时才解析，所以只看种类。
    ///
    /// 以前这里写的是 `any(kind == "link")`，只用 Clash 订阅（没有手动链接）的用户
    /// 就永远不会自动刷新流量 —— 岛上的百分比一直停在导入时的值。
    fn has_refreshable(&self) -> bool {
        self.items.iter().any(|item| match item.kind.as_str() {
            "link" => !item.url.is_empty(),
            "verge" => true,
            _ => false,
        })
    }

    pub(crate) fn poll(&mut self) {
        while let Ok((id, result)) = self.rx.try_recv() {
            self.pending.remove(&id);
            if let Some(item) = self.items.iter_mut().find(|item| item.id == id) {
                match result {
                    Ok(fetched) => {
                        if let Some(name) = fetched.name.filter(|name| !name.trim().is_empty()) {
                            // Clash 快照沿用原名称；导入链接首次获取时采用订阅商名称。
                            if !item.is_verge() && !self.names.contains_key(&id) { item.name = name; }
                        }
                        item.upload = fetched.upload;
                        item.download = fetched.download;
                        item.total = fetched.total;
                        item.expire = fetched.expire;
                        item.reset = fetched.reset;
                        item.reset_day = fetched.reset_day;
                        item.updated = now();
                        item.error.clear();
                        self.succeeded = true;
                        diag(&format!("{id} 刷新成功：{}/{} 字节", item.upload + item.download, item.total));
                    }
                    Err(error) => {
                        if self.batch_error.is_empty() { self.batch_error = error.clone(); }
                        diag(&format!("{id} 刷新失败：{error}"));
                        item.error = error;
                        self.failed = true;
                    }
                }
            }
        }
        self.loading = !self.pending.is_empty();
        if !self.loading {
            if let Some(active) = self.active.take() {
                let detail = if self.batch_error.trim().is_empty() { "请检查网络或订阅链接".to_owned() } else { self.batch_error.clone() };
                self.note = match active {
                    Active::Refresh if self.failed && !self.succeeded => format!("订阅商刷新失败：{detail}"),
                    Active::Refresh if self.failed => format!("部分订阅刷新失败：{detail}"),
                    Active::Refresh => "已从订阅商更新流量".into(),
                    Active::Auto if self.failed => format!("自动刷新失败：{detail}"),
                    Active::Auto => "已自动从订阅商更新流量".into(),
                    Active::Fetch if self.failed && !self.succeeded => format!("订阅信息获取失败：{detail}"),
                    Active::Fetch if self.failed => format!("部分订阅信息获取失败：{detail}"),
                    Active::Fetch => "已从订阅商获取订阅信息".into(),
                };
                self.failed = false;
                let succeeded = self.succeeded;
                self.succeeded = false;
                if succeeded { self.save(); }
            }
        }
    }

    fn import_link(&mut self) {
        let value = self.link.trim().to_owned();
        if !(value.starts_with("https://") || value.starts_with("http://")) {
            self.note = "请输入以 http:// 或 https:// 开头的订阅链接".into();
            return;
        }
        if self.items.iter().any(|item| item.url == value) {
            self.note = "该链接已经导入过".into();
            return;
        }
        let id = format!("link:{}", digest(&value));
        let source = host_of(&value).unwrap_or_else(|| "订阅链接".into());
        self.items.push(Item { id: id.clone(), name: source.clone(), kind: "link".into(), url: value.clone(), source, upload: 0, download: 0, total: 0, expire: 0, reset: 0, reset_day: 0, updated: 0, error: "正在获取订阅信息…".into() });
        self.selected = id.clone();
        self.link.clear();
        self.note = "正在获取订阅信息…".into();
        self.active = Some(Active::Fetch);
        self.failed = false;
        self.succeeded = false;
        self.batch_error.clear();
        self.save();
        self.fetch(id, value);
    }

    fn import_script(&mut self) {
        let value = self.script.trim().to_owned();
        let path = PathBuf::from(&value);
        let extension = path.extension().and_then(|ext| ext.to_str()).unwrap_or_default().to_ascii_lowercase();
        if !path.is_file() || !matches!(extension.as_str(), "js" | "yaml" | "yml") {
            self.note = "请填写本机已有的 .js / .yaml / .yml 脚本路径".into();
            return;
        }
        if self.items.iter().any(|item| item.url == value) {
            self.note = "该脚本已经导入过".into();
            return;
        }
        let name = path.file_name().and_then(|name| name.to_str()).unwrap_or("脚本").to_owned();
        let id = format!("script:{}", digest(&value));
        self.items.push(Item { id: id.clone(), name, kind: "script".into(), url: value.clone(), source: "本地脚本".into(), upload: 0, download: 0, total: 0, expire: 0, reset: 0, reset_day: 0, updated: now(), error: String::new() });
        self.selected = id;
        self.script.clear();
        self.note = "脚本已添加".into();
        self.save();
    }

    fn remove(&mut self, id: &str) {
        if let Some(index) = self.items.iter().position(|item| item.id == id) {
            let item = self.items.remove(index);
            if item.is_verge() { self.hidden.insert(item.id.clone()); }
            self.names.remove(id);
            self.pending.remove(id);
            self.ensure_selected();
            self.save();
            self.note = "已移除订阅".into();
        }
    }

    fn fetch(&mut self, id: String, url: String) {
        if self.pending.contains(&id) { return; }
        self.pending.insert(id.clone());
        self.loading = true;
        let tx = self.tx.clone();
        std::thread::spawn(move || { let result = fetch(&url); let _ = tx.send((id, result)); });
    }

    /// 只刷新已加入链接的流量，不读取/合并 Clash 配置。
    fn refresh_all(&mut self) {
        self.next_auto = 0.0;
        self.prefer_link_selected();
        self.refresh(false);
    }

    fn refresh(&mut self, auto: bool) {
        // 链接订阅和 Clash 快照都刷新；后者从 profiles.yaml 取订阅地址，不读它缓存的流量。
        let verge_sources = verge_urls();
        let mut targets: Vec<(String, String)> = Vec::new();
        let mut seen = HashSet::new();
        let mut missing = Vec::new();
        for item in &mut self.items {
            match item.kind.as_str() {
                "link" if !item.url.is_empty() => {
                    seen.insert(item.url.clone());
                    targets.push((item.id.clone(), item.url.clone()));
                }
                "verge" => {
                    if let Some(url) = verge_sources.get(&item.id) {
                        item.source = host_of(url).unwrap_or_else(|| "Clash Verge".into());
                        if seen.insert(url.clone()) { targets.push((item.id.clone(), url.clone())); }
                    } else {
                        missing.push(item.id.clone());
                    }
                }
                _ => {}
            }
        }
        for id in missing {
            if let Some(item) = self.items.iter_mut().find(|item| item.id == id) {
                item.error = "Clash 中找不到该订阅的链接".into();
            }
        }
        if targets.is_empty() {
            self.active = None;
            self.loading = false;
            // 自动刷新拿不到地址时静默跳过：别每 5 分钟把页内提示改成一条无关的说明。
            if !auto { self.note = "没有可刷新的订阅（未找到订阅链接）".into(); }
            return;
        }
        self.active = Some(if auto { Active::Auto } else { Active::Refresh });
        self.failed = false;
        self.succeeded = false;
        self.batch_error.clear();
        self.note = if auto { "正在自动刷新流量…".into() } else { "正在刷新流量…".into() };
        for (id, url) in targets { self.fetch(id, url); }
    }

    /// 用户显式触发：把 Clash Verge 当前订阅合并进来；刷新不会调用这里。
    fn sync_verge(&mut self) {
        let before: HashMap<String, (u64, u64, u64, u64)> = self.items.iter().filter(|item| item.is_verge())
            .map(|item| (item.id.clone(), (item.upload, item.download, item.total, item.expire))).collect();
        self.merge_verge();
        self.dedupe();
        self.save();
        let added = self.items.iter().filter(|item| item.is_verge() && !before.contains_key(&item.id)).count();
        let updated = self.items.iter().filter(|item| item.is_verge()).filter(|item| before.get(&item.id).is_some_and(|old| *old != (item.upload, item.download, item.total, item.expire))).count();
        let mut note = if added + updated > 0 { format!("已从 Clash 同步：新增 {added}，更新 {updated}") } else { "已从 Clash 同步，订阅没有变化".into() };
        let skipped = self.hidden_restorable();
        if skipped > 0 { note.push_str(&format!("；另有 {skipped} 个已移除的订阅仍在 Clash 中，可点「恢复已移除」找回")); }
        self.note = note;
    }

    /// 是否有被移除（hidden）的 Clash 订阅记录；不读配置文件，可每帧调用。
    pub(crate) fn has_hidden(&self) -> bool { !self.hidden.is_empty() }

    fn hidden_restorable(&self) -> usize {
        let urls = verge_urls();
        self.hidden.iter().filter(|id| urls.contains_key(*id)).count()
    }

    /// 把「已移除但 Clash 里仍然存在」的订阅重新加回来。
    ///
    /// 以前删除 Clash 订阅会写进 hidden，同步时永久跳过，界面上也没有任何恢复入口 ——
    /// 用户误删一次，之后就永远少一条订阅。
    pub(crate) fn restore_hidden(&mut self) {
        let urls = verge_urls();
        let before = self.hidden.len();
        self.hidden.retain(|id| !urls.contains_key(id));
        if self.hidden.len() == before {
            self.note = "没有可恢复的订阅（Clash 中已不存在）".into();
            return;
        }
        self.merge_verge();
        self.dedupe();
        self.save();
        self.note = "已恢复 Clash 中仍存在的订阅".into();
    }

    fn dedupe(&mut self) {
        // 同一份订阅用链接导入后，不再重复显示它的 Clash 镜像。
        // 匹配条件必须是「同主机 + 同名」：只比主机的话，同一家机场的其它订阅
        // 会连带被删掉，同步出来就少一条。
        let mirrors: HashSet<(String, String)> = self.items.iter()
            .filter(|item| item.kind == "link")
            .map(|item| (item.source.trim().to_lowercase(), item.name.trim().to_lowercase()))
            .filter(|(source, name)| !source.is_empty() && !name.is_empty())
            .collect();
        self.items.retain(|item| {
            if !item.is_verge() { return true; }
            let source = item.source.trim().to_lowercase();
            if source.is_empty() { return true; }
            !mirrors.contains(&(source, item.name.trim().to_lowercase()))
        });
        // 只按 id 去重：名字相同的不同订阅（同机场多套餐、都叫「Clash 订阅」）必须各自保留。
        let mut seen: HashSet<String> = HashSet::new();
        self.items.retain(|item| seen.insert(item.id.clone()));
        self.prefer_link_selected();
    }
}


impl App {
    pub(crate) fn subscription_bar_count(&self) -> usize {
        if !self.settings.visible_pages[SUBSCRIPTION_PAGE] || self.settings.minimal || self.subscriptions.items.is_empty() { 0 } else { 1 }
    }

    /// 订阅徽标占用的完整宽度：图标 + 间距 + 百分比文字 + 右内边距。
    pub(crate) fn subscription_bar_width(&self, ctx: &egui::Context) -> f32 {
        let text = self.subscriptions.items.iter().find(|item| item.id == self.subscriptions.selected)
            .and_then(|item| item.percent()).map(percent_text).unwrap_or_else(|| "--".into());
        let text_w = ctx.fonts(|fonts| fonts.layout_no_wrap(text, theme::font(theme::size::PILL_CLOCK, W::Bold), theme::WHITE).size().x).ceil();
        (SUB_ICON + SUB_GAP + text_w + SUB_PAD).max(crate::bar_layout::SUBSCRIPTION_WIDTH)
    }

    pub(crate) fn draw_subscription_bar(&mut self, c: &Card, cx: f32, layout: &crate::bar_layout::Layout) {
        let Some(item) = self.subscriptions.items.iter().find(|item| item.id == self.subscriptions.selected).cloned() else { return; };
        let Some(slot) = layout.subscription else { return; };
        let Some(offset) = layout.x.get(slot).copied().flatten() else { return; };
        let width = layout.widths.get(slot).copied().unwrap_or(crate::bar_layout::SUBSCRIPTION_WIDTH);
        let alpha = layout.pet_clearance(slot);
        let faded = c.faded(alpha);
        let c = if alpha < 0.8 { &faded.ghost() } else { &faded };
        // 槽位内部从左边排：图标 → 间距 → 百分比，右边留一点内边距。
        let left = cx + offset - width / 2.0;
        subscription_icon_card(c, left, 3.0, SUB_ICON);
        let text = item.percent().map(percent_text).unwrap_or_else(|| "--".into());
        c.text(left + SUB_ICON + SUB_GAP, 21.0, &text, theme::size::PILL_CLOCK, W::Bold, theme::WHITE, H::Left);
        let summary = if item.total > 0 { format!("{} · {}\n{} / {}", item.name, text, bytes(item.used()), bytes(item.total)) } else { format!("{}\n尚未获取流量信息", item.name) };
        if c.hit(left, 1.0, width, 28.0, "subscription-pin").on_hover_text(summary).clicked() {
            self.show_page(SUBSCRIPTION_PAGE);
        }
    }
}

impl App {
    pub(crate) fn subscription_settings(&mut self, ui: &mut egui::Ui) {
        self.subscriptions.poll();
        settings_card(ui, |ui| {
            let mut visible = self.settings.visible_pages[SUBSCRIPTION_PAGE];
            setting_row(ui, "常驻岛内", "关闭后订阅页不在岛上显示，也不读取订阅信息", &mut visible);
            if visible != self.settings.visible_pages[SUBSCRIPTION_PAGE] {
                self.set_page_visible(SUBSCRIPTION_PAGE, visible);
            }
        });
        ui.add_space(10.0);

        ui.horizontal(|ui| {
            let width = (ui.available_width() - 76.0).max(120.0);
            subscription_input(ui, &mut self.subscriptions.link, "订阅文件链接", width, 30.0);
            if ui.add(egui::Button::new(egui::RichText::new("新建").color(Color32::WHITE)).fill(Color32::from_rgb(0, 122, 255))).clicked() {
                self.subscriptions.import_link();
            }
        });
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 90.0).max(120.0);
            subscription_input(ui, &mut self.subscriptions.script, "脚本文件路径（.js / .yaml）", width, 28.0);
            if ui.button("导入脚本").clicked() { self.subscriptions.import_script(); }
        });
        if !self.subscriptions.note.is_empty() {
            ui.add_space(4.0);
            ui.label(egui::RichText::new(&self.subscriptions.note).size(11.0).color(ui.visuals().weak_text_color()));
        }

        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("订阅列表").size(12.0).strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let refresh = if self.subscriptions.loading { "刷新中…" } else { "刷新流量" };
                if ui.add_enabled(!self.subscriptions.loading, egui::Button::new(refresh)).on_hover_text("直接请求订阅链接，读取订阅商 subscription-userinfo；不使用 Clash 缓存或本地连接统计").clicked() { self.subscriptions.refresh_all(); }
                if ui.add_enabled(!self.subscriptions.loading, egui::Button::new("从 Clash 同步")).on_hover_text("仅在点击时读取 Clash Verge 订阅，刷新不会自动同步").clicked() { self.subscriptions.sync_verge(); }
                if self.subscriptions.has_hidden() && ui.button("恢复已移除").on_hover_text("把之前在岛仔里移除、但 Clash 中仍存在的订阅加回来").clicked() { self.subscriptions.restore_hidden(); }
            });
        });
        ui.add_space(6.0);

        let items = self.subscriptions.items.clone();
        if items.is_empty() {
            settings_card(ui, |ui| { ui.label(egui::RichText::new("还没有订阅。在上方粘贴订阅链接后点“新建”。").size(12.0).color(ui.visuals().weak_text_color())); });
            return;
        }
        let mut remove = None;
        let mut select = None;
        for item in items {
            let fill = crate::settings_theme::color(ui.ctx(), Color32::from_rgb(35, 35, 38), Color32::WHITE);
            egui::Frame::new().fill(fill).corner_radius(10).inner_margin(egui::Margin::symmetric(16, 12)).show(ui, |ui| {
                ui.set_width((ui.available_width() - 1.0).max(0.0));
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.push_id(item.id.clone(), |ui| {
                    ui.horizontal(|ui| {
                        subscription_icon(ui, 26.0);
                        let mut name = item.name.clone();
                        let width = (ui.available_width() - 140.0).max(80.0);
                        if subscription_input(ui, &mut name, "订阅名称", width, 26.0).changed() {
                            self.subscriptions.names.insert(item.id.clone(), name.clone());
                            if let Some(target) = self.subscriptions.items.iter_mut().find(|target| target.id == item.id) { target.name = name; }
                            self.subscriptions.save();
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("移除").clicked() { remove = Some(item.id.clone()); }
                            if ui.selectable_label(self.subscriptions.selected == item.id, "当前").clicked() { select = Some(item.id.clone()); }
                        });
                    });
                    let source = if item.source.is_empty() { "未知来源".to_owned() } else { item.source.clone() };
                    let source_label = if item.kind == "link" { format!("来源 {source}（订阅商）") } else if item.kind == "verge" { format!("Clash 快照 · {source}") } else { "本地脚本".to_owned() };
                    ui.label(egui::RichText::new(source_label).size(10.5).color(ui.visuals().weak_text_color()));
                    if item.kind != "script" {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(egui::RichText::new("已用").size(10.0).color(ui.visuals().weak_text_color()));
                            ui.label(egui::RichText::new(bytes(item.used())).size(12.0).strong());
                            ui.add_space(8.0);
                            ui.label(egui::RichText::new("剩余").size(10.0).color(ui.visuals().weak_text_color()));
                            ui.label(egui::RichText::new(item.remaining().map(bytes).unwrap_or_else(|| "未知".into())).size(12.0).strong());
                            ui.add_space(8.0);
                            ui.label(egui::RichText::new("总量").size(10.0).color(ui.visuals().weak_text_color()));
                            ui.label(egui::RichText::new(if item.total > 0 { bytes(item.total) } else { "未知".into() }).size(12.0).strong());
                        });
                        if let Some(percent) = item.percent() {
                            ui.add(egui::ProgressBar::new((percent / 100.0).clamp(0.0, 1.0)).desired_height(5.0).fill(Color32::from_rgb(0, 122, 255)));
                        }
                        if !item.error.is_empty() {
                            ui.label(egui::RichText::new(&item.error).size(10.5).color(Color32::from_rgb(214, 108, 60)));
                        }
                        let expanded = self.subscriptions.expanded.contains(&item.id);
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(format!("更新 {} · 重置 {} · {}", date_text(item.updated), reset_text(&item), expire_text(item.expire))).size(10.0).color(ui.visuals().weak_text_color()));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.small_button(if expanded { "收起" } else { "详情" }).clicked() {
                                    if expanded { self.subscriptions.expanded.remove(&item.id); } else { self.subscriptions.expanded.insert(item.id.clone()); }
                                }
                            });
                        });
                        if expanded {
                            ui.label(egui::RichText::new(format!("上传 {} · 下载 {}", bytes(item.upload), bytes(item.download))).size(10.0).color(ui.visuals().weak_text_color()));
                            ui.label(egui::RichText::new("数据来源：订阅商返回的 subscription-userinfo，不是 Clash 缓存或本地连接统计").size(9.5).color(ui.visuals().weak_text_color()));
                        }
                    } else {
                        ui.label(egui::RichText::new("本地脚本，无流量信息").size(10.5).color(ui.visuals().weak_text_color()));
                    }
                });
            });
            ui.add_space(8.0);
        }
        if let Some(id) = select { self.subscriptions.selected = id; self.subscriptions.save(); }
        if let Some(id) = remove { self.subscriptions.remove(&id); }
        ui.label(egui::RichText::new("刷新会直接请求订阅链接并从订阅商读取 subscription-userinfo；不读取 Clash 缓存，也不使用本地连接统计。").size(10.5).color(ui.visuals().weak_text_color()));
    }

    pub(crate) fn page_subscription(&mut self, c: &Card) {
        self.subscriptions.poll();
        let items = self.subscriptions.items.clone();
        if items.is_empty() {
            c.text(15.0, 66.0, "还没有订阅", 11.5, W::Semibold, theme::WHITE, H::Left);
            c.text(15.0, 85.0, "在设置 → 订阅中导入链接或脚本", 9.5, W::Regular, theme::DIM, H::Left);
            return;
        }
        // 订阅切换：最多显示三个名称，超过时用右侧箭头循环。
        let selected = items.iter().position(|item| item.id == self.subscriptions.selected).unwrap_or(0);
        let start = selected.saturating_sub(1).min(items.len().saturating_sub(3));
        for (slot, item) in items.iter().skip(start).take(3).enumerate() {
            let x = 15.0 + slot as f32 * 128.0;
            let on = item.id == self.subscriptions.selected;
            if on { c.fill(x, 30.0, 122.0, 21.0, 6.0, theme::BTN); }
            c.text(x + 61.0, 45.0, &c.fit(&item.name, 9.5, W::Regular, 110.0), 9.5, W::Regular, if on { theme::WHITE } else { theme::GRAY }, H::Center);
            if c.hit(x, 30.0, 122.0, 21.0, ("sub-tab", item.id.clone())).clicked() {
                self.subscriptions.selected = item.id.clone();
                self.subscriptions.save();
            }
        }
        if items.len() > 3 {
            if c.hit(363.0, 30.0, 26.0, 21.0, "sub-next").clicked() {
                let next = (selected + 1) % items.len();
                self.subscriptions.selected = items[next].id.clone();
                self.subscriptions.save();
            }
            c.text(376.0, 44.0, "›", 15.0, W::Regular, theme::GRAY, H::Center);
        }
        let Some(item) = self.subscriptions.items.iter().find(|item| item.id == self.subscriptions.selected).cloned() else { return; };
        let expanded = self.subscriptions.expanded.contains(&item.id);
        let (x, y, w, h) = (15.0, 60.0, 386.0, 128.0);
        c.fill(x, y, w, h, 10.0, theme::BTN);
        if c.hit(x, y, w, h, "sub-card").on_hover_text(if expanded { "点击收起详情" } else { "点击查看完整订阅详情" }).clicked() {
            if expanded { self.subscriptions.expanded.remove(&item.id); } else { self.subscriptions.expanded.insert(item.id.clone()); }
        }
        subscription_icon_card(c, 27.0, 72.0, 28.0);
        c.text(66.0, 85.0, &c.fit(&item.name, 12.0, W::Semibold, 250.0), 12.0, W::Semibold, theme::WHITE, H::Left);
        if let Some(percent) = item.percent() {
            c.text(389.0, 85.0, &percent_text(percent), 13.0, W::Semibold, theme::BLUE, H::Right);
        }
        c.text(66.0, 101.0, &c.fit(&format!("来自 {}", if item.source.is_empty() { "Clash 订阅" } else { &item.source }), 9.0, W::Regular, 260.0), 9.0, W::Regular, theme::GRAY, H::Left);
        c.fill(27.0, 111.0, 362.0, 1.0, 0.5, Color32::from_rgb(58, 58, 62));
        c.text(27.0, 126.0, "已用", 9.0, W::Regular, theme::GRAY, H::Left);
        c.text(58.0, 126.0, &bytes(item.used()), 9.5, W::Semibold, theme::WHITE, H::Left);
        c.text(220.0, 126.0, "剩余", 9.0, W::Regular, theme::GRAY, H::Left);
        c.text(251.0, 126.0, &item.remaining().map(bytes).unwrap_or_else(|| "未知".into()), 9.5, W::Semibold, theme::WHITE, H::Left);
        c.text(27.0, 140.0, "总量", 9.0, W::Regular, theme::GRAY, H::Left);
        let total = if item.total > 0 { bytes(item.total) } else { "未知".into() };
        c.text(58.0, 140.0, &total, 9.5, W::Semibold, theme::WHITE, H::Left);
        c.text(220.0, 140.0, "重置", 9.0, W::Regular, theme::GRAY, H::Left);
        c.text(251.0, 140.0, &c.fit(&reset_text(&item), 9.5, W::Semibold, 138.0), 9.5, W::Semibold, theme::WHITE, H::Left);
        if let Some(percent) = item.percent() {
            let bar_w = 362.0;
            c.fill(27.0, 148.0, bar_w, 4.0, 2.0, Color32::from_rgb(58, 58, 62));
            let filled = (bar_w * (percent / 100.0)).clamp(2.0, bar_w);
            c.fill(27.0, 148.0, filled, 4.0, 2.0, theme::BLUE);
        }
        c.text(27.0, 163.0, &c.fit(&format!("更新 {} · {}", date_text(item.updated), expire_text(item.expire)), 8.5, W::Regular, 330.0), 8.5, W::Regular, theme::DIM, H::Left);
        if expanded {
            c.text(27.0, 178.0, &format!("上传 {} · 下载 {}", bytes(item.upload), bytes(item.download)), 9.0, W::Regular, theme::GRAY, H::Left);
            c.text(389.0, 178.0, "来源：订阅商", 9.0, W::Regular, theme::DIM, H::Right);
        }
        if !item.error.is_empty() {
            c.text(27.0, 190.0, &c.fit(&item.error, 9.0, W::Regular, 360.0), 9.0, W::Regular, Color32::from_rgb(214, 108, 60), H::Left);
        }
    }
}


/// 订阅页输入框：统一边框、背景、占位文字，并让单行文字垂直居中。
fn subscription_input(ui: &mut egui::Ui, text: &mut String, hint: &str, width: f32, height: f32) -> egui::Response {
    ui.scope(|ui| {
        let dark = ui.visuals().dark_mode;
        let border = if dark { Color32::from_gray(96) } else { Color32::from_gray(168) };
        let hover = if dark { Color32::from_gray(132) } else { Color32::from_gray(120) };
        let fill = if dark { Color32::from_rgb(40, 40, 44) } else { Color32::WHITE };
        let text_color = if dark { Color32::WHITE } else { Color32::from_rgb(28, 32, 38) };
        let hint_color = if dark { Color32::from_gray(150) } else { Color32::from_gray(118) };
        let visuals = ui.visuals_mut();
        visuals.extreme_bg_color = fill;
        visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, border);
        visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, hover);
        visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0, Color32::from_rgb(0, 122, 255));
        ui.add_sized(
            [width, height],
            egui::TextEdit::singleline(text)
                .hint_text(egui::RichText::new(hint).color(hint_color))
                .vertical_align(egui::Align::Center)
                .margin(egui::Margin::symmetric(9, 5))
                .text_color(text_color),
        )
    })
    .inner
}

fn subscription_icon(ui: &mut egui::Ui, size: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    ui.painter().rect_filled(rect, 6.0, Color32::from_rgb(228, 238, 252));
    let color = Color32::from_rgb(0, 122, 255);
    let center = rect.center();
    ui.painter().line_segment([center + egui::vec2(0.0, -size * 0.28), center + egui::vec2(0.0, size * 0.06)], egui::Stroke::new(2.0, color));
    ui.painter().line_segment([center + egui::vec2(-size * 0.18, size * 0.02), center + egui::vec2(0.0, size * 0.2)], egui::Stroke::new(2.0, color));
    ui.painter().line_segment([center + egui::vec2(size * 0.18, size * 0.02), center + egui::vec2(0.0, size * 0.2)], egui::Stroke::new(2.0, color));
    ui.painter().line_segment([center + egui::vec2(-size * 0.22, size * 0.3), center + egui::vec2(size * 0.22, size * 0.3)], egui::Stroke::new(2.0, color));
}

/// 订阅徽标内部间距：图标 24、图标与文字 3、右侧内边距 6。
const SUB_ICON: f32 = 24.0;
const SUB_GAP: f32 = 3.0;
const SUB_PAD: f32 = 6.0;

fn subscription_icon_card(c: &Card, x: f32, y: f32, size: f32) {
    c.fill(x, y, size, size, 7.0, Color32::from_rgb(24, 58, 92));
    let cx = x + size / 2.0;
    let cy = y + size / 2.0;
    c.fill(cx - 1.0, cy - 8.0, 2.0, 10.0, 1.0, theme::BLUE);
    c.fill(cx - 5.0, cy + 0.0, 10.0, 2.0, 1.0, theme::BLUE);
    c.fill(cx - 3.0, cy + 3.0, 6.0, 2.0, 1.0, theme::BLUE);
    c.fill(cx - 6.0, cy + 7.0, 12.0, 2.0, 1.0, theme::BLUE);
}

fn fetch(url: &str) -> Result<Fetched, String> {
    let proxy = ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy", "HTTP_PROXY", "http_proxy"]
        .iter().find_map(|key| std::env::var(key).ok().filter(|value| !value.trim().is_empty()))
        .or_else(crate::quota::system_proxy);
    let mut builder = ureq::AgentBuilder::new().try_proxy_from_env(false).timeout_connect(Duration::from_secs(10)).timeout_read(Duration::from_secs(15)).timeout_write(Duration::from_secs(15));
    if let Some(proxy) = proxy { builder = builder.proxy(ureq::Proxy::new(&proxy).map_err(|_| "代理地址无效".to_owned())?); }
    let agent = builder.build();
    let response = agent.get(url).set("User-Agent", "clash-verge/v2.5.10").set("Accept", "*/*").call().map_err(|error| match error {
        ureq::Error::Status(code, _) => format!("订阅返回 HTTP {code}"),
        _ => "无法连接订阅地址，请检查网络或代理".to_owned(),
    })?;
    let name = response.header("profile-title").and_then(decode_title)
        .or_else(|| response.header("content-disposition").and_then(filename));
    let (upload, download, total, expire, reset, reset_day) = parse_userinfo(response.header("subscription-userinfo").unwrap_or_default());
    if upload == 0 && download == 0 && total == 0 {
        return Err("订阅商未返回 subscription-userinfo 流量信息".into());
    }
    Ok(Fetched { name, upload, download, total, expire, reset, reset_day })
}

fn decode_title(value: &str) -> Option<String> {
    let raw = value.trim();
    let decoded = raw.strip_prefix("base64:").map(|text| {
        base64::engine::general_purpose::STANDARD.decode(text.trim()).ok().and_then(|bytes| String::from_utf8(bytes).ok())
    }).unwrap_or_else(|| Some(raw.to_owned()))?;
    (!decoded.trim().is_empty()).then(|| decoded.trim().to_owned())
}

fn filename(value: &str) -> Option<String> {
    let name = value.split("filename*=UTF-8''").nth(1).or_else(|| value.split("filename=").nth(1))?;
    Some(percent_decode(name.trim_matches('"').trim()))
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                out.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn parse_userinfo(value: &str) -> (u64, u64, u64, u64, u64, u8) {
    let mut upload = 0;
    let mut download = 0;
    let mut total = 0;
    let mut expire = 0;
    let mut reset = 0;
    let mut reset_day = 0;
    for part in value.split(';') {
        let Some((key, raw)) = part.split_once('=') else { continue; };
        let number = raw.trim().parse().unwrap_or(0);
        match key.trim() {
            "upload" => upload = number,
            "download" => download = number,
            "total" => total = number,
            "expire" => expire = number,
            "reset" | "reset_time" | "reset_at" => reset = number,
            "reset_day" => reset_day = number.clamp(0, 31) as u8,
            _ => {}
        }
    }
    (upload, download, total, expire, reset, reset_day)
}

/// 只解析 Clash 订阅的 uid → URL，供刷新时直连订阅商；URL 不写入岛仔数据。
fn verge_urls() -> HashMap<String, String> {
    let Some(base) = std::env::var_os("APPDATA").map(PathBuf::from) else { return HashMap::new(); };
    let path = base.join("io.github.clash-verge-rev.clash-verge-rev").join("profiles.yaml");
    let Ok(raw) = std::fs::read_to_string(path) else { return HashMap::new(); };
    let mut result = HashMap::new();
    let mut uid = String::new();
    let mut kind = String::new();
    let mut url = String::new();
    for line in raw.lines() {
        let indent = line.len() - line.trim_start().len();
        let trimmed = line.trim_start();
        if trimmed.starts_with("- uid:") && indent == 0 {
            if kind == "remote" && !uid.is_empty() && !url.is_empty() {
                result.insert(format!("verge:{uid}"), url.clone());
            }
            uid = trimmed.trim_start_matches("- uid:").trim().to_owned();
            kind.clear();
            url.clear();
            continue;
        }
        if indent == 2 {
            if let Some(value) = trimmed.strip_prefix("type:") { kind = value.trim().to_owned(); }
            else if let Some(value) = trimmed.strip_prefix("url:") { url = value.trim().trim_matches('"').to_owned(); }
        }
    }
    if kind == "remote" && !uid.is_empty() && !url.is_empty() {
        result.insert(format!("verge:{uid}"), url);
    }
    result
}

fn verge_items() -> Vec<Item> {
    let Some(base) = std::env::var_os("APPDATA").map(PathBuf::from) else { return Vec::new(); };
    let path = base.join("io.github.clash-verge-rev.clash-verge-rev").join("profiles.yaml");
    let Ok(raw) = std::fs::read_to_string(path) else { return Vec::new(); };
    let mut result = Vec::new();
    let mut current: Option<(String, String, String, String, u64, u64, u64, u64, u64)> = None;
    for line in raw.lines() {
        let indent = line.len() - line.trim_start().len();
        let trimmed = line.trim_start();
        if trimmed.starts_with("- uid:") && indent == 0 {
            if let Some(item) = current.take().and_then(verge_item) { result.push(item); }
            current = Some((trimmed.trim_start_matches("- uid:").trim().to_owned(), String::new(), String::new(), String::new(), 0, 0, 0, 0, 0));
            continue;
        }
        let Some((_, kind, name, url, updated, upload, download, total, expire)) = current.as_mut() else { continue; };
        if indent == 2 {
            if let Some(value) = trimmed.strip_prefix("type:") { *kind = value.trim().to_owned(); }
            else if let Some(value) = trimmed.strip_prefix("name:") { *name = value.trim().trim_matches('"').to_owned(); }
            else if let Some(value) = trimmed.strip_prefix("url:") { *url = value.trim().trim_matches('"').to_owned(); }
            else if let Some(value) = trimmed.strip_prefix("updated:") { *updated = value.trim().parse().unwrap_or(0); }
        } else if indent == 4 {
            if let Some(value) = trimmed.strip_prefix("upload:") { *upload = value.trim().parse().unwrap_or(0); }
            else if let Some(value) = trimmed.strip_prefix("download:") { *download = value.trim().parse().unwrap_or(0); }
            else if let Some(value) = trimmed.strip_prefix("total:") { *total = value.trim().parse().unwrap_or(0); }
            else if let Some(value) = trimmed.strip_prefix("expire:") { *expire = value.trim().parse().unwrap_or(0); }
        }
    }
    if let Some(item) = current.take().and_then(verge_item) { result.push(item); }
    result
}

fn verge_item((uid, kind, name, url, updated, upload, download, total, expire): (String, String, String, String, u64, u64, u64, u64, u64)) -> Option<Item> {
    if kind != "remote" { return None; }
    Some(Item {
        id: format!("verge:{uid}"),
        name: if name.is_empty() || name == "null" { "Clash 订阅".into() } else { name },
        kind: "verge".into(),
        url: String::new(),
        source: host_of(&url).unwrap_or_else(|| "Clash Verge".into()),
        upload, download, total, expire, reset: 0, reset_day: 0, updated,
        error: String::new(),
    })
}

/// 订阅相关诊断：只写 `diagnostics/subscription.log`，便于排查「流量不自动刷新」。
fn diag(line: &str) {
    use std::io::Write;
    let dir = crate::model::config_dir().join("diagnostics");
    let _ = std::fs::create_dir_all(&dir);
    let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("subscription.log")) else { return; };
    let stamp = chrono::Local::now().format("%m-%d %H:%M:%S");
    let _ = writeln!(file, "[{stamp}] {line}");
}

fn digest(value: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, value.as_bytes()).as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

fn now() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() }

fn host_of(value: &str) -> Option<String> {
    let rest = value.split("://").nth(1).unwrap_or(value);
    let host = rest.split('/').next()?.trim();
    (!host.is_empty()).then(|| host.to_owned())
}

fn bytes(value: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut number = value as f64;
    let mut unit = 0;
    while number >= 1024.0 && unit < UNITS.len() - 1 { number /= 1024.0; unit += 1; }
    if unit == 0 { format!("{value} B") } else if number >= 100.0 { format!("{number:.0} {}", UNITS[unit]) } else { format!("{number:.1} {}", UNITS[unit]) }
}

fn percent_text(percent: f32) -> String {
    if percent >= 10.0 { format!("{percent:.0}%") } else if percent >= 1.0 { format!("{percent:.1}%") } else { format!("{percent:.2}%") }
}

fn date_text(epoch: u64) -> String {
    if epoch == 0 { return "未知".into(); }
    chrono::DateTime::from_timestamp(epoch as i64, 0).map(|time| time.with_timezone(&chrono::Local).format("%m-%d %H:%M").to_string()).unwrap_or_else(|| "未知".into())
}

fn reset_text(item: &Item) -> String {
    if item.reset > 0 {
        date_text(item.reset)
    } else if item.reset_day > 0 {
        format!("每月 {} 日", item.reset_day)
    } else {
        "未提供".into()
    }
}

fn expire_text(expire: u64) -> String {
    if expire == 0 { "长期有效".into() } else { date_text(expire) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, kind: &str, name: &str, source: &str, url: &str) -> Item {
        Item {
            id: id.into(), name: name.into(), kind: kind.into(), url: url.into(), source: source.into(),
            upload: 0, download: 0, total: 0, expire: 0, reset: 0, reset_day: 0, updated: 0, error: String::new(),
        }
    }

    fn state() -> State { State::load() }

    /// 名字相同的两个 Clash 订阅是不同条目，必须都同步进来。
    ///
    /// 以前 `merge_verge` 会"名字已存在就跳过"，于是同机场的两个套餐、
    /// 或都叫「Clash 订阅」的条目，只有第一个能出现。
    #[test]
    fn merge_keeps_clash_profiles_with_the_same_name() {
        let mut state = state();
        state.merge_items(vec![
            item("verge:a", "verge", "机场", "a.example", ""),
            item("verge:b", "verge", "机场", "b.example", ""),
        ]);
        assert_eq!(state.items.len(), 2, "同名但 id 不同的订阅都应保留");
        // 再来一轮同步（内容变化）仍然只有两条，不重复追加。
        state.merge_items(vec![
            item("verge:a", "verge", "机场", "a.example", ""),
            item("verge:b", "verge", "机场", "b.example", ""),
        ]);
        assert_eq!(state.items.len(), 2);
    }

    /// 已移除（hidden）的订阅不会被同步回来，但数量可以查出来并恢复。
    #[test]
    fn removed_verge_profile_stays_hidden_until_restored() {
        let mut state = state();
        state.hidden.insert("verge:a".into());
        state.merge_items(vec![item("verge:a", "verge", "机场", "a.example", "")]);
        assert!(state.items.is_empty(), "已移除的订阅不应被同步回来");
        assert!(state.has_hidden());
    }

    /// 链接和 Clash 指向同一份订阅时只留一份；但「同主机不同订阅」不能连带删掉。
    #[test]
    fn dedupe_only_drops_the_mirror_with_the_same_host_and_name() {
        let mut state = state();
        state.items = vec![
            item("link:1", "link", "机场 A", "a.example", "https://a.example/sub"),
            item("verge:a", "verge", "机场 A", "a.example", ""),
            item("verge:b", "verge", "机场 B", "a.example", ""),
        ];
        state.dedupe();
        let ids: Vec<_> = state.items.iter().map(|item| item.id.as_str()).collect();
        assert!(ids.contains(&"link:1"));
        assert!(!ids.contains(&"verge:a"), "同一份订阅的 Clash 镜像应让位给链接");
        assert!(ids.contains(&"verge:b"), "同主机的其它订阅不能被一起删掉");
    }

    /// 只有 Clash 订阅（没有手动链接）时也要自动刷新流量。
    ///
    /// 以前 `tick` 只要 `kind == "link"` 才刷新，这类用户永远停在导入时的百分比。
    #[test]
    fn only_clash_subscriptions_are_still_refreshable() {
        let mut state = state();
        state.items = vec![item("verge:a", "verge", "机场", "a.example", "")];
        assert!(state.has_refreshable(), "Clash 快照也算可刷新目标");
        state.items = vec![item("script:1", "script", "脚本", "本地脚本", "C:/x.js")];
        assert!(!state.has_refreshable(), "脚本没有流量接口");
        state.items = vec![item("link:1", "link", "空链接", "a.example", "")];
        assert!(!state.has_refreshable(), "没有地址的链接不刷新");
        state.items = vec![item("link:1", "link", "机场", "a.example", "https://a.example/sub")];
        assert!(state.has_refreshable());
    }

    /// 自动刷新没有可请求的地址时，不能把页内提示改成噪音。
    #[test]
    fn automatic_refresh_without_targets_keeps_the_note() {
        let mut state = state();
        state.note = "已从 Clash 同步：新增 1".into();
        state.refresh(true);
        assert_eq!(state.note, "已从 Clash 同步：新增 1");
        // 手动刷新仍然给出说明。
        state.refresh(false);
        assert!(state.note.contains("没有可刷新的订阅"));
    }
}
