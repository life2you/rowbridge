//! 三栏面板：连接、库表、批次选项、进度。

use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::{
    checkbox::Checkbox, input::Input, scroll::ScrollableElement as _, Icon, IconName,
    WindowExt as _, *,
};
use gpui_kit::*;
use rowbridge_core::config::CursorStart;
use rowbridge_core::preflight::Severity;

use crate::app::RowBridgeApp;
use crate::model::*;
use crate::views::{card_head, chip, divider, field_label, label, mono, panel_card};

impl RowBridgeApp {
    pub(crate) fn side_pane(&self, side: DbSide, cx: &mut Context<Self>) -> AnyElement {
        let border = cx.theme().border;
        let card_bg = cx.theme().title_bar;
        let muted = cx.theme().muted_foreground;
        let success = cx.theme().success;
        let accent = cx.theme().accent;

        let (icon, connected) = match side {
            DbSide::Src => (IconName::Network, !self.src_schemas.is_empty()),
            DbSide::Dst => (IconName::HardDrive, !self.dst_schemas.is_empty()),
        };

        let mut head = card_head(side.title(), icon, muted, border);
        head = head.child(div().flex_1()).child(chip(
            if connected { "已连接" } else { "未连接" },
            if connected { success } else { muted },
            accent,
        ));

        let mut body = v_flex().flex_1().min_h_0().gap_3().p_3();
        body = body.child(self.source_selector(side, cx));
        body = body.child(self.schema_selector(side, cx));
        body = body.child(divider(border));
        body = match side {
            DbSide::Src => body.child(self.table_section(cx)),
            DbSide::Dst => body.child(self.dst_section(cx)),
        };

        panel_card(card_bg, border)
            .w(px(320.))
            .h_full()
            .flex_shrink_0()
            .child(head)
            .child(body)
            .into_any_element()
    }

    // ------------------------------------------------------------ 数据源 & 数据库下拉选择

    fn source_selector(&self, side: DbSide, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        let tag = match side {
            DbSide::Src => "src",
            DbSide::Dst => "dst",
        };
        let panel = self.panel(side);
        let current_saved_id = panel.saved_id.clone();
        let current_conn = self
            .saved
            .iter()
            .find(|c| Some(&c.id) == current_saved_id.as_ref());

        let view_entity = cx.entity().clone();
        let saved_list = self.saved.clone();

        let display_label = if let Some(conn) = current_conn {
            if conn.readonly {
                format!("{} [只读]", conn.name)
            } else {
                conn.name.clone()
            }
        } else {
            "选择数据源…".to_string()
        };

        let btn = Button::new(format!("source-dropdown-{tag}"))
            .w_full()
            .outline()
            .dropdown_caret(true)
            .label(display_label);

        let dropdown = btn.dropdown_menu_with_anchor(Anchor::TopLeft, move |menu, _, _| {
            let view_entity = view_entity.clone();
            let saved_list = saved_list.clone();
            let current_saved_id = current_saved_id.clone();
            let mut menu = menu.min_w(px(260.));
            if saved_list.is_empty() {
                menu = menu.item(PopupMenuItem::new("（暂无已保存数据源）").disabled(true));
            } else {
                for conn in &saved_list {
                    let id = conn.id.clone();
                    let name = conn.name.clone();
                    let addr = format!("{}:{}", conn.host, conn.port);
                    let checked = current_saved_id.as_deref() == Some(&id);
                    let disabled = side == DbSide::Dst && conn.readonly;
                    let ro_tag = if conn.readonly { " [只读]" } else { "" };
                    let view_entity = view_entity.clone();
                    menu = menu.item(
                        PopupMenuItem::new(format!("{name}{ro_tag} ({addr})"))
                            .checked(checked)
                            .disabled(disabled)
                            .on_click(move |_, window, cx| {
                                view_entity.update(cx, |this, cx| {
                                    this.pick_saved(side, &id, window, cx);
                                    cx.notify();
                                });
                            }),
                    );
                }
            }
            menu = menu
                .separator()
                .item(PopupMenuItem::new("管理数据源…").on_click(move |_, _, cx| {
                    view_entity.update(cx, |this, cx| {
                        this.view = Tab::Sources;
                        cx.notify();
                    });
                }));
            menu
        });

        let mut col = v_flex().gap_1();
        col = col.child(
            h_flex()
                .items_center()
                .justify_between()
                .child(field_label("数据源", muted))
                .child(
                    Button::new(format!("manage-sources-{tag}"))
                        .xsmall()
                        .ghost()
                        .label("管理")
                        .tooltip("前往数据源管理页")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.view = Tab::Sources;
                            cx.notify();
                        })),
                ),
        );
        col = col.child(dropdown);
        if side == DbSide::Dst && self.dst_is_readonly() {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(danger)
                    .child("已启用只读保护：禁止写入或同步表结构"),
            );
        }
        if let Some((false, err)) = &panel.note {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(danger)
                    .truncate()
                    .child(err.clone()),
            );
        }
        col.into_any_element()
    }

    fn schema_selector(&self, side: DbSide, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let tag = match side {
            DbSide::Src => "src",
            DbSide::Dst => "dst",
        };
        let panel = self.panel(side);
        let is_busy = panel.busy;
        let current_schema = self.schema(side);
        let schemas = self.schemas(side).to_vec();
        let has_schemas = !schemas.is_empty();

        let view_entity = cx.entity().clone();

        let display_label = if is_busy {
            "加载中…".to_string()
        } else if let Some(schema) = current_schema.clone() {
            schema
        } else if has_schemas {
            "选择数据库…".to_string()
        } else {
            "暂无数据库".to_string()
        };

        let btn = Button::new(format!("schema-dropdown-{tag}"))
            .w_full()
            .outline()
            .dropdown_caret(true)
            .disabled(is_busy || !has_schemas)
            .label(display_label);

        let dropdown = btn.dropdown_menu_with_anchor(Anchor::TopLeft, move |menu, _, _| {
            let view_entity = view_entity.clone();
            let schemas = schemas.clone();
            let current_schema = current_schema.clone();
            let mut menu = menu.min_w(px(240.)).max_h(px(320.)).scrollable(true);
            for s in &schemas {
                let name = s.name.clone();
                let checked = current_schema.as_deref() == Some(&name);
                let view_entity = view_entity.clone();
                menu = menu.item(PopupMenuItem::new(name.clone()).checked(checked).on_click(
                    move |_, _, cx| {
                        view_entity.update(cx, |this, cx| {
                            this.choose_schema(side, &name, cx);
                            cx.notify();
                        });
                    },
                ));
            }
            menu
        });

        let missing_wanted = if side == DbSide::Dst {
            self.missing_target_schema()
        } else {
            None
        };

        let mut col = v_flex()
            .gap_1()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(field_label("数据库", muted))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .children(if !self.schemas(side).is_empty() {
                                Some(label(format!("{} 个", self.schemas(side).len()), muted))
                            } else {
                                None
                            })
                            .child(
                                Button::new(format!("refresh-schemas-{tag}"))
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::RefreshCw)
                                    .tooltip("重新加载数据库列表")
                                    .disabled(is_busy)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.refresh_schemas(side, cx);
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(dropdown);

        if let Some(name) = missing_wanted {
            let warning = cx.theme().warning;
            col = col.child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(
                        Icon::new(IconName::CircleAlert)
                            .xsmall()
                            .text_color(warning),
                    )
                    .child(div().text_xs().text_color(warning).child(format!(
                        "目标端没有同名库 {name}，点「加入任务并开始」时可创建"
                    ))),
            );
        }

        col.into_any_element()
    }

    fn set_toggle(&mut self, key: &str, value: bool) {
        match key {
            "create-table" => self.opt.create_table = value,
            "create-db" => self.opt.create_database = value,
            "strip-fk" => self.opt.strip_foreign_keys = value,
            "strip-ai" => self.opt.strip_auto_increment = value,
            "map-coll" => self.opt.map_collation = value,
            "add-cols" => self.opt.add_missing_columns = value,
            "fk-off" => self.opt.disable_foreign_key_checks = value,
            "truncate" => self.opt.truncate_target = value,
            "relax-sql" => self.opt.relax_sql_mode = value,
            "continue" => self.opt.continue_on_error = value,
            _ => {}
        }
    }

    // ------------------------------------------------------------ 表清单

    fn table_section(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        let accent = cx.theme().accent;
        let hover_bg = cx.theme().accent;
        let selected_bg = cx.theme().list_active;

        let filtered = self.filtered_tables(cx);
        let filter_str = self.table_filter.read(cx).value().trim().to_string();
        let is_filtered = !filter_str.is_empty();

        let count_label = if is_filtered {
            format!("已选 {} / 匹配 {}", self.selected_count(), filtered.len())
        } else {
            format!("已选 {} / 共 {}", self.selected_count(), self.tables.len())
        };

        let mut head = h_flex()
            .items_center()
            .gap_2()
            .child(Icon::new(IconName::Frame).xsmall().text_color(muted))
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .child(count_label),
            )
            .child(div().flex_1());

        head = head
            .child(
                Button::new("sel-all")
                    .xsmall()
                    .ghost()
                    .label(if is_filtered {
                        "全选匹配"
                    } else {
                        "全选"
                    })
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.select_filtered_tables(true, cx);
                        cx.notify();
                    })),
            )
            .child(
                Button::new("sel-none")
                    .xsmall()
                    .ghost()
                    .label("清空")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.select_all_tables(false);
                        cx.notify();
                    })),
            );

        let search_bar = h_flex().items_center().gap_1().child(
            div()
                .flex_1()
                .child(Input::new(&self.table_filter).small().cleanable(true)),
        );

        let filtered_rows: Vec<(usize, TableRow)> =
            filtered.into_iter().map(|(i, r)| (i, r.clone())).collect();
        let row_count = filtered_rows.len();

        let content: AnyElement = if self.loading_tables {
            div()
                .flex_1()
                .min_h_0()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(Icon::new(IconName::Loader).xsmall().text_color(muted))
                        .child(label("加载表清单…", muted)),
                )
                .into_any_element()
        } else if self.tables.is_empty() {
            div()
                .flex_1()
                .min_h_0()
                .child(label("选择数据库后自动加载表清单", muted))
                .into_any_element()
        } else if row_count == 0 && is_filtered {
            div()
                .flex_1()
                .min_h_0()
                .child(label("没有匹配的表", muted))
                .into_any_element()
        } else {
            let scroll_handle = self.table_list_scroll.clone();
            div()
                .id("table-scroll-wrap")
                .flex_1()
                .min_h_0()
                .relative()
                .child(
                    uniform_list(
                        "table-uniform-list",
                        row_count,
                        cx.processor(
                            move |_this, visible_range: std::ops::Range<usize>, _window, cx| {
                                let mut items = Vec::with_capacity(visible_range.len());
                                for row_ix in visible_range {
                                    let Some((i, row)) = filtered_rows.get(row_ix) else {
                                        continue;
                                    };
                                    let i = *i;
                                    let name = row.name.clone();
                                    let toggle_name = row.name.clone();
                                    let selected = row.selected;
                                    let disabled = row.unsupported.is_some();
                                    let mut item = h_flex()
                                        .w_full()
                                        .h(px(24.))
                                        .gap_2()
                                        .items_center()
                                        .px_1()
                                        .rounded_sm()
                                        .hover(move |s| s.bg(hover_bg))
                                        .child(
                                            Checkbox::new(format!("tbl-{i}"))
                                                .xsmall()
                                                .checked(selected)
                                                .disabled(disabled)
                                                .on_change(cx.listener(
                                                    move |this, checked, _, cx| {
                                                        this.toggle_table(&toggle_name, *checked);
                                                        cx.notify();
                                                    },
                                                )),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_xs()
                                                .truncate()
                                                .child(name.clone()),
                                        )
                                        .child(
                                            div()
                                                .w(px(64.))
                                                .text_right()
                                                .child(mono(human_rows(row.rows_estimate), muted)),
                                        );

                                    match (&row.unsupported, &row.primary_key) {
                                        (Some(reason), _) => {
                                            let short = if reason.starts_with("复合主键") {
                                                "复合主键"
                                            } else if reason.starts_with("非整型主键") {
                                                "非整型主键"
                                            } else {
                                                reason.as_str()
                                            };
                                            item = item.child(chip(short, danger, accent));
                                        }
                                        (None, Some(pk)) => {
                                            item =
                                                item.child(chip(format!("PK {pk}"), muted, accent));
                                        }
                                        _ => {}
                                    }
                                    if selected {
                                        item = item.bg(selected_bg);
                                    }
                                    items.push(item);
                                }
                                items
                            },
                        ),
                    )
                    .size_full()
                    .track_scroll(&scroll_handle),
                )
                .vertical_scrollbar(&scroll_handle)
                .into_any_element()
        };

        v_flex()
            .flex_1()
            .min_h_0()
            .gap_2()
            .child(head)
            .child(search_bar)
            .child(content)
            .into_any_element()
    }

    // ------------------------------------------------------------ 目标状态

    fn dst_section(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let success = cx.theme().success;
        let warning = cx.theme().warning;
        let border = cx.theme().border;

        let create = self
            .report
            .as_ref()
            .map(|r| r.tables.iter().filter(|t| t.needs_create_table).count())
            .unwrap_or(0);
        let existing = self
            .report
            .as_ref()
            .map(|r| r.tables.iter().filter(|t| t.target_rows_exists).count())
            .unwrap_or(0);
        let alter: usize = self
            .report
            .as_ref()
            .map(|r| r.tables.iter().map(|t| t.alter_sqls.len()).sum())
            .unwrap_or(0);
        let has_schema_work = create > 0 || alter > 0;

        let stat = |name: &'static str, value: String, color: Hsla| -> AnyElement {
            h_flex()
                .justify_between()
                .items_center()
                .h(px(24.))
                .child(label(name, muted))
                .child(div().child(mono(value, color)))
                .into_any_element()
        };

        let dst_ro = self.dst_is_readonly();
        let schema_btn_label = if dst_ro {
            "目标只读，禁止同步结构".to_string()
        } else if self.syncing_schema {
            "同步结构中…".to_string()
        } else if !has_schema_work {
            if self.report.is_some() {
                "表结构已一致 (无需同步)".to_string()
            } else {
                "同步表结构 (需先预检)".to_string()
            }
        } else {
            let mut parts = Vec::new();
            if create > 0 {
                parts.push(format!("建表 {create}"));
            }
            if alter > 0 {
                parts.push(format!("补列 {alter}"));
            }
            format!("同步表结构 ({})", parts.join(" · "))
        };

        let diff_btn_label = if self.diffing_schema {
            "对比中…".to_string()
        } else if self.selected_count() > 0 {
            format!("结构对比 ({} 表)", self.selected_count())
        } else {
            "整库结构对比".to_string()
        };

        let pf_tab_label = match &self.report {
            Some(r) => format!("预检与 DDL ({})", r.tables.len()),
            None => "预检与 DDL".to_string(),
        };
        let diff_tab_label = match &self.schema_diff {
            Some(d) => {
                let n = d.different_count + d.missing_in_target_count + d.missing_in_source_count;
                if n > 0 {
                    format!("结构对比 ({n} 差异)")
                } else {
                    "结构对比 (一致)".to_string()
                }
            }
            None => "结构对比".to_string(),
        };

        let pf_btn = Button::new("dst-mode-pf").xsmall().label(pf_tab_label);
        let pf_btn = if self.dst_panel_mode == DstPanelMode::Preflight {
            pf_btn.primary()
        } else {
            pf_btn.ghost()
        }
        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
            this.dst_panel_mode = DstPanelMode::Preflight;
            cx.notify();
        }));

        let diff_tab_btn = Button::new("dst-mode-diff").xsmall().label(diff_tab_label);
        let diff_tab_btn = if self.dst_panel_mode == DstPanelMode::Diff {
            diff_tab_btn.primary()
        } else {
            diff_tab_btn.ghost()
        }
        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
            this.dst_panel_mode = DstPanelMode::Diff;
            cx.notify();
        }));

        let panel_content = match self.dst_panel_mode {
            DstPanelMode::Preflight => self.report_block(cx),
            DstPanelMode::Diff => self.schema_diff_block(cx),
        };

        v_flex()
            .flex_1()
            .min_h_0()
            .gap_2()
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(IconName::ChartPie).xsmall().text_color(muted))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .child("目标状态"),
                    ),
            )
            .child(stat("将新建表", create.to_string(), warning))
            .child(stat("已有数据", existing.to_string(), success))
            .child(stat("待补列", alter.to_string(), warning))
            .child(divider(border))
            .child(
                v_flex()
                    .gap_1p5()
                    .child(
                        Button::new("sync-schema")
                            .small()
                            .outline()
                            .icon(IconName::Replace)
                            .label(schema_btn_label)
                            .disabled(dst_ro || !has_schema_work || self.syncing_schema)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.do_sync_schema(cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("diff-schema-btn")
                            .small()
                            .outline()
                            .icon(IconName::Search)
                            .label(diff_btn_label)
                            .tooltip("只读深度对比源/目标表的列类型、可空性、默认值、索引及触发器差异")
                            .disabled(!self.can_diff_schema())
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.do_diff_schema(cx);
                                cx.notify();
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_1()
                    .p_0p5()
                    .rounded_md()
                    .bg(cx.theme().accent)
                    .child(div().flex_1().child(pf_btn))
                    .child(div().flex_1().child(diff_tab_btn)),
            )
            .child(
                div()
                    .id("report-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(panel_content),
            )
            .into_any_element()
    }

    // ------------------------------------------------------------ 中间：批次

    pub(crate) fn center_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        // 同步页只负责「组批次」：任务一旦开始就交给「进行中」，
        // 这里不再渲染任何运行中任务的进度/日志，避免阻塞下一个任务的创建。
        v_flex()
            .flex_1()
            .min_w(px(430.))
            .h_full()
            .min_h_0()
            .gap_2()
            .child(self.batch_card(cx))
            .into_any_element()
    }

    fn batch_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let border = cx.theme().border;
        let card_bg = cx.theme().title_bar;
        let muted = cx.theme().muted_foreground;
        let accent = cx.theme().accent;

        let warning = cx.theme().warning;
        let mut head = card_head("同步批次", IconName::Replace, muted, border);
        head = head.child(chip(
            format!(
                "已选 {} 张 · 估算 {} 行",
                self.selected_count(),
                human_rows(self.estimated_rows())
            ),
            muted,
            accent,
        ));

        let src_label = self.src_schema.clone().unwrap_or_else(|| "源库".into());
        let dst_label = self
            .dst_schema
            .clone()
            .or_else(|| self.dst_schema_wanted.clone())
            .unwrap_or_else(|| "目标库".into());
        // 库名不同不阻断，但要一眼能看出来
        let differ = self.schema_names_differ();
        let dst_color = if differ { warning } else { muted };
        let mut route = h_flex()
            .gap_1()
            .items_center()
            .child(div().text_xs().text_color(muted).child(src_label))
            .child(
                Icon::new(IconName::ArrowRight)
                    .xsmall()
                    .text_color(dst_color),
            )
            .child(div().text_xs().text_color(dst_color).child(dst_label));
        if differ {
            route = route.child(chip("库名不同", warning, accent));
        }
        if self.missing_target_schema().is_some() {
            route = route.child(chip("目标库待创建", warning, accent));
        }
        if self.dst_is_readonly() {
            route = route.child(chip("目标只读保护", cx.theme().danger, accent));
        }
        head = head.child(route).child(div().flex_1());

        head = head
            .child(
                Button::new("do-preflight")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Search)
                    .label(if self.preflighting { "预检中…" } else { "预检" })
                    .disabled(!self.can_preflight())
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.do_preflight(cx);
                        cx.notify();
                    })),
            )
            .child(
                    Button::new("do-start")
                        .xsmall()
                        .primary()
                        .icon(IconName::Play)
                        .label("加入任务并开始")
                        .disabled(!self.can_start())
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            // 目标库还没建：先确认是否创建，确认后预检 + 自动开始
                            if let Some(name) = this.missing_target_schema() {
                                let entity = cx.entity().clone();
                                let dst_host = this.dst.host_text(cx);
                                let dst_port = this.dst.port_text(cx);
                                let src_schema = this.src_schema.clone().unwrap_or_default();
                                window.open_alert_dialog(cx, move |alert, _w, _cx| {
                                    let entity = entity.clone();
                                    let name = name.clone();
                                    let dst_host = dst_host.clone();
                                    let dst_port = dst_port.clone();
                                    let src_schema = src_schema.clone();
                                    alert
                                        .confirm()
                                        .title("目标库不存在")
                                        .description(format!(
                                            "目标实例 {dst_host}:{dst_port} 上没有数据库 `{name}`。\n\n\
                                             将沿用源库 {src_schema} 的字符集与排序规则创建它，\
                                             然后自动预检并开始同步。要继续吗？"
                                        ))
                                        .ok_text("创建并开始")
                                        .cancel_text("取消")
                                        .on_ok(move |_e, _w, cx| {
                                            let name = name.clone();
                                            entity.update(cx, |this, cx| {
                                                this.create_target_db_and_start(name, cx);
                                            });
                                            true
                                        })
                                });
                                return;
                            }

                            let to_truncate = this.will_truncate_any();
                            if !to_truncate.is_empty() {
                                let entity = cx.entity().clone();
                                let dst_schema = this.dst_schema.clone().unwrap_or_default();
                                let dst_host = this.dst.host_text(cx);
                                let dst_port = this.dst.port_text(cx);
                                let count = to_truncate.len();
                                let preview_names = to_truncate.iter().take(8).cloned().collect::<Vec<_>>().join(", ");
                                let tables_str = if count > 8 {
                                    format!("{preview_names} 等共 {count} 张表")
                                } else {
                                    preview_names
                                };
                                window.open_alert_dialog(cx, move |alert, _w, _cx| {
                                    let entity = entity.clone();
                                    alert
                                        .confirm()
                                        .title("⚠️ 高风险确认：清空目标表")
                                        .description(format!(
                                            "以下目标表将在数据同步前被【清空】(TRUNCATE TABLE)：\n\n\
                                             目标实例：{dst_host}:{dst_port}\n\
                                             目标数据库：{dst_schema}\n\
                                             清空表：{tables_str}\n\n\
                                             此操作将永久清空目标表已有数据，且不可撤销！确定要继续吗？"
                                        ))
                                        .ok_variant(ButtonVariant::Danger)
                                        .ok_text("确认清空并开始")
                                        .cancel_text("取消")
                                        .on_ok(move |_e, _w, cx| {
                                            entity.update(cx, |this, cx| {
                                                this.do_start(cx);
                                            });
                                            true
                                        })
                                });
                            } else {
                                this.do_start(cx);
                            }
                        cx.notify();
                    })),
            );

        let mut body = v_flex().flex_1().min_h_0().gap_2().p_3();
        body = body.child(self.batch_row(cx));

        if self.show_advanced {
            body = body.child(self.advanced_grid(cx));
        }

        let selected_count = self.selected_count();
        let valid_count = self
            .tables
            .iter()
            .filter(|t| t.unsupported.is_none())
            .count();
        let planned_total: u64 = self
            .tables
            .iter()
            .filter(|t| t.selected)
            .map(|t| {
                self.report
                    .as_ref()
                    .and_then(|r| r.tables.iter().find(|rt| rt.table == t.name))
                    .map(|rt| rt.planned_rows)
                    .unwrap_or(t.rows_estimate)
            })
            .sum();

        let footer = h_flex()
            .h(px(32.))
            .px_2()
            .items_center()
            .justify_between()
            .text_xs()
            .text_color(muted)
            .border_t_1()
            .border_color(border)
            .child(div().child(format!(
                "已选择 {}/{} 张表 · 预计总行数 {} 行",
                selected_count,
                valid_count,
                human_rows(planned_total)
            )))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Button::new("btn-clear-sel")
                            .xsmall()
                            .ghost()
                            .label("清空选择")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.select_all_tables(false);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("btn-reset-overrides")
                            .xsmall()
                            .ghost()
                            .label("重置所有表配置")
                            .tooltip("清除所有表的表级区间、过滤条件和高级覆盖")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.reset_all_overrides();
                                cx.notify();
                            })),
                    ),
            );

        let scroll_elem = if self.editing.is_some() {
            div()
                .id("selected-scroll")
                .h(px(100.))
                .flex_shrink_0()
                .overflow_y_scrollbar()
                .child(self.selected_list(cx))
        } else {
            div()
                .id("selected-scroll")
                .flex_1()
                .min_h(px(100.))
                .overflow_y_scrollbar()
                .child(self.selected_list(cx))
        };

        body = body.child(divider(border)).child(scroll_elem).child(footer);

        if self.editing.is_some() {
            body = body.child(
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(self.editor_panel(cx)),
            );
        }

        panel_card(card_bg, border)
            .flex_1()
            .min_h_0()
            .child(head)
            .child(body)
            .into_any_element()
    }

    #[allow(dead_code)]
    fn options_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let accent = cx.theme().accent;

        let mut seg = h_flex().gap_1().p_1().rounded_md().bg(accent);
        for mode in [CursorMode::Full, CursorMode::Resume, CursorMode::Custom] {
            let button = Button::new(format!("gm-{}", mode.label()))
                .xsmall()
                .label(mode.label());
            let button = if self.opt.cursor == mode {
                button.primary()
            } else {
                button.ghost()
            };
            seg = seg.child(
                button.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.opt.cursor = mode;
                    this.invalidate_report();
                    cx.notify();
                })),
            );
        }

        let mut row = h_flex().gap_3().items_center().flex_shrink_0().child(
            h_flex()
                .gap_2()
                .items_center()
                .child(field_label("全局游标", muted))
                .child(seg),
        );

        if self.opt.cursor == CursorMode::Custom {
            row = row
                .child(
                    v_flex()
                        .gap_1()
                        .child(field_label("起始 ID（含）", muted))
                        .child(
                            div()
                                .w(px(120.))
                                .child(Input::new(&self.opt.global_start).small()),
                        ),
                )
                .child(
                    v_flex()
                        .gap_1()
                        .child(field_label("结束 ID（含）", muted))
                        .child(
                            div()
                                .w(px(120.))
                                .child(Input::new(&self.opt.global_end).small()),
                        ),
                );
        }

        row.into_any_element()
    }

    fn batch_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;

        h_flex()
            .gap_2()
            .items_end()
            .flex_wrap()
            .flex_shrink_0()
            .child(
                v_flex()
                    .w(px(58.))
                    .gap_1()
                    .child(field_label("表并发", muted))
                    .child(Input::new(&self.opt.parallelism).small()),
            )
            .child(
                v_flex()
                    .w(px(66.))
                    .gap_1()
                    .child(field_label("单表线程", muted))
                    .child(Input::new(&self.opt.table_parallelism).small()),
            )
            .child(
                v_flex()
                    .w(px(80.))
                    .gap_1()
                    .child(field_label("批大小", muted))
                    .child(Input::new(&self.opt.batch_size).small()),
            )
            .child(
                v_flex()
                    .w(px(86.))
                    .gap_1()
                    .child(field_label("批量上限", muted))
                    .child(Input::new(&self.opt.max_batch_size).small()),
            )
            .child(
                h_flex().gap_2().items_center().h(px(30.)).child(
                    Checkbox::new("adaptive")
                        .small()
                        .checked(self.opt.adaptive_batch)
                        .label("自适应批大小")
                        .on_change(cx.listener(|this, checked, _, cx| {
                            this.opt.adaptive_batch = *checked;
                            this.invalidate_report();
                            cx.notify();
                        })),
                ),
            )
            .child(div().flex_1())
            .child(
                Button::new("adv-toggle")
                    .xsmall()
                    .ghost()
                    .icon(if self.show_advanced {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .icon(IconName::Settings2)
                    .label("高级选项")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.show_advanced = !this.show_advanced;
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    fn advanced_grid(&self, cx: &mut Context<Self>) -> AnyElement {
        let accent = cx.theme().accent;
        let danger = cx.theme().danger;
        let toggles: [(&'static str, &str, bool); 10] = [
            ("create-table", "自动建表", self.opt.create_table),
            ("create-db", "自动建库", self.opt.create_database),
            ("add-cols", "缺列自动补", self.opt.add_missing_columns),
            ("strip-fk", "移除外键约束", self.opt.strip_foreign_keys),
            ("strip-ai", "移除自增属性", self.opt.strip_auto_increment),
            ("map-coll", "collation 映射", self.opt.map_collation),
            (
                "fk-off",
                "关闭外键检查",
                self.opt.disable_foreign_key_checks,
            ),
            ("truncate", "⚠️ 清空目标表", self.opt.truncate_target),
            ("relax-sql", "放宽 sql_mode", self.opt.relax_sql_mode),
            ("continue", "失败继续其它表", self.opt.continue_on_error),
        ];

        let mut grid = v_flex().gap_1();
        for chunk in toggles.chunks(3) {
            let mut row = h_flex().gap_4();
            for (id, text, value) in chunk {
                let id = id.to_string();
                let key = id.clone();
                let is_truncate = id == "truncate";
                let cb = Checkbox::new(format!("adv-{id}"))
                    .xsmall()
                    .checked(*value)
                    .label(text.to_string())
                    .on_change(cx.listener(move |this, checked, _, cx| {
                        this.set_toggle(&key, *checked);
                        this.invalidate_report();
                        cx.notify();
                    }));
                let el = if is_truncate && *value {
                    div()
                        .w(px(140.))
                        .px_1()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .border_color(danger)
                        .child(cb)
                } else {
                    div().w(px(140.)).child(cb)
                };
                row = row.child(el);
            }
            grid = grid.child(row);
        }

        div()
            .flex_shrink_0()
            .p_2()
            .rounded_md()
            .bg(accent)
            .child(grid)
            .into_any_element()
    }

    fn selected_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let primary = cx.theme().primary;
        let accent = cx.theme().accent;
        let hover_bg = cx.theme().list_hover;
        let danger = cx.theme().danger;
        let warning = cx.theme().warning;
        let info = cx.theme().info;
        let fg = cx.theme().foreground;
        let global_tp = self.opt.usize_of(&self.opt.table_parallelism, cx, 1).max(1);

        let planned_of = |name: &str| -> Option<u64> {
            self.report
                .as_ref()
                .and_then(|r| r.tables.iter().find(|t| t.table == name))
                .map(|t| t.planned_rows)
        };

        // 预检是否拿到了源库精确行数；拿不到时界面用 ≈ 标记为估算值。
        let planned_exact_of = |name: &str| -> bool {
            self.report
                .as_ref()
                .and_then(|r| r.tables.iter().find(|t| t.table == name))
                .map(|t| t.planned_rows_exact)
                .unwrap_or(false)
        };

        let mut list = v_flex().gap_1();

        if self.selected_count() == 0 {
            return list
                .child(
                    v_flex()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .py_8()
                        .rounded_md()
                        .border_1()
                        .border_dashed()
                        .border_color(border)
                        .child(Icon::new(IconName::Frame).text_color(muted))
                        .child(div().text_xs().text_color(muted).child("还没有选中任何表"))
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child("在左侧勾选要同步的表，再点「预检」"),
                        ),
                )
                .into_any_element();
        }

        // 表头
        let valid_count = self
            .tables
            .iter()
            .filter(|t| t.unsupported.is_none())
            .count();
        let all_selected = self.selected_count() > 0 && self.selected_count() == valid_count;

        let header = h_flex()
            .h(px(28.))
            .px_2()
            .gap_1()
            .items_center()
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(muted)
            .border_b_1()
            .border_color(border)
            .bg(accent)
            .child(
                div().w(px(18.)).flex_shrink_0().child(
                    Checkbox::new("th-chk-all")
                        .checked(all_selected)
                        .on_change(cx.listener(move |this, checked: &bool, _, cx| {
                            this.select_all_tables(*checked);
                            cx.notify();
                        })),
                ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w(px(100.))
                    .gap_1()
                    .items_center()
                    .child("表 ↑"),
            )
            .child(div().w(px(38.)).flex_shrink_0().child("主键"))
            .child(
                div()
                    .w(px(52.))
                    .flex_shrink_0()
                    .text_right()
                    .child("行数(估)"),
            )
            .child(
                div()
                    .w(px(52.))
                    .flex_shrink_0()
                    .text_right()
                    .child("源 MAX"),
            )
            .child(
                div()
                    .w(px(74.))
                    .flex_shrink_0()
                    .justify_center()
                    .child("模式"),
            )
            .child(
                div()
                    .w(px(50.))
                    .flex_shrink_0()
                    .justify_center()
                    .child("起始 ID"),
            )
            .child(
                div()
                    .w(px(50.))
                    .flex_shrink_0()
                    .justify_center()
                    .child("结束 ID"),
            )
            .child(
                div()
                    .w(px(52.))
                    .flex_shrink_0()
                    .text_right()
                    .child("预计行数"),
            )
            .child(div().w(px(52.)).flex_shrink_0().text_right().child(""));

        list = list.child(header);

        for (i, row) in self.tables.iter().enumerate().filter(|(_, t)| t.selected) {
            let name = row.name.clone();
            let edit_name = row.name.clone();
            let remove_name = row.name.clone();

            let mode_label = match row.over.cursor {
                None | Some(CursorStart::Full) => "全量",
                Some(CursorStart::Resume) => "续跑",
                Some(CursorStart::Custom) => "自定义",
            };

            let start_disp = row.over.start_id.as_deref().unwrap_or("-");
            let end_disp = row.over.end_id.as_deref().unwrap_or("不限");

            let has_filter = row
                .over
                .filter
                .as_ref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            let has_override = row.over.has_any();

            let planned = planned_of(&row.name).unwrap_or(row.rows_estimate);
            let planned_exact = planned_exact_of(&row.name);

            let view_entity = cx.entity().clone();
            let tbl_name_for_menu = name.clone();

            let mode_dropdown = Button::new(format!("tbl-mode-{i}"))
                .xsmall()
                .outline()
                .dropdown_caret(true)
                .label(mode_label)
                .dropdown_menu_with_anchor(Anchor::TopLeft, move |menu, _, _| {
                    let view_entity = view_entity.clone();
                    let tname = tbl_name_for_menu.clone();
                    menu.item(PopupMenuItem::new("全量").on_click({
                        let ve = view_entity.clone();
                        let tn = tname.clone();
                        move |_, _, cx| {
                            ve.update(cx, |this, cx| {
                                this.set_table_cursor(&tn, Some(CursorStart::Full));
                                cx.notify();
                            });
                        }
                    }))
                    .item(PopupMenuItem::new("续跑").on_click({
                        let ve = view_entity.clone();
                        let tn = tname.clone();
                        move |_, _, cx| {
                            ve.update(cx, |this, cx| {
                                this.set_table_cursor(&tn, Some(CursorStart::Resume));
                                cx.notify();
                            });
                        }
                    }))
                    .item(PopupMenuItem::new("自定义").on_click({
                        let ve = view_entity.clone();
                        let tn = tname.clone();
                        move |_, window, cx| {
                            ve.update(cx, |this, cx| {
                                this.set_table_cursor(&tn, Some(CursorStart::Custom));
                                this.start_edit(&tn, window, cx);
                                cx.notify();
                            });
                        }
                    }))
                });

            let mut row_item = h_flex()
                .gap_1()
                .items_center()
                .h(px(32.))
                .px_2()
                .rounded_md()
                .border_b_1()
                .border_color(border)
                .hover(move |s| s.bg(hover_bg));

            // 1. 复选框
            row_item = row_item.child(
                div().w(px(18.)).flex_shrink_0().child(
                    Checkbox::new(format!("tbl-chk-{i}"))
                        .checked(true)
                        .on_change(cx.listener({
                            let remove_name = remove_name.clone();
                            move |this, checked: &bool, _, cx| {
                                this.toggle_table(&remove_name, *checked);
                                cx.notify();
                            }
                        })),
                ),
            );

            // 2. 表名
            let mut name_cell = h_flex()
                .flex_1()
                .min_w(px(100.))
                .gap_1()
                .items_center()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .truncate()
                        .child(name.clone()),
                );

            if has_filter {
                name_cell = name_cell.child(chip("过滤", warning, accent));
            }

            let eff_tp = row.over.table_parallelism.unwrap_or(global_tp).max(1);
            if eff_tp > 1 {
                name_cell = name_cell.child(chip(format!("{eff_tp}线程"), info, accent));
            } else if row.over.table_parallelism == Some(1) && global_tp > 1 {
                name_cell = name_cell.child(chip("单线程", muted, accent));
            }

            if row.over.truncate == Some(true) {
                name_cell = name_cell.child(chip("清空", danger, accent));
            }

            row_item = row_item.child(name_cell);

            // 3. 主键
            row_item = row_item.child(
                div()
                    .w(px(38.))
                    .flex_shrink_0()
                    .child(mono(row.primary_key.as_deref().unwrap_or("-"), muted)),
            );

            // 4. 行数(估)
            row_item = row_item.child(
                div()
                    .w(px(52.))
                    .flex_shrink_0()
                    .text_right()
                    .child(mono(human_rows(row.rows_estimate), muted)),
            );

            // 5. 源 MAX
            row_item = row_item.child(
                div()
                    .w(px(52.))
                    .flex_shrink_0()
                    .text_right()
                    .child(mono(row.source_max_pk.as_deref().unwrap_or("-"), muted)),
            );

            // 6. 模式下拉框
            row_item = row_item.child(div().w(px(74.)).flex_shrink_0().child(mode_dropdown));

            // 7. 起始 ID
            let edit_n1 = edit_name.clone();
            row_item = row_item.child(
                div().w(px(50.)).flex_shrink_0().child(
                    Button::new(format!("btn-start-{i}"))
                        .w_full()
                        .xsmall()
                        .outline()
                        .label(start_disp)
                        .tooltip("点击设置起始 ID")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.start_edit(&edit_n1, window, cx);
                            cx.notify();
                        })),
                ),
            );

            // 8. 结束 ID
            let edit_n2 = edit_name.clone();
            row_item = row_item.child(
                div().w(px(50.)).flex_shrink_0().child(
                    Button::new(format!("btn-end-{i}"))
                        .w_full()
                        .xsmall()
                        .outline()
                        .label(end_disp)
                        .tooltip("点击设置结束 ID")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.start_edit(&edit_n2, window, cx);
                            cx.notify();
                        })),
                ),
            );

            // 9. 预计行数（无 ≈ 前缀表示源库精确统计值）
            row_item = row_item.child(div().w(px(52.)).flex_shrink_0().text_right().child(mono(
                format!(
                    "{}{}",
                    if planned_exact { "" } else { "≈" },
                    human_rows(planned)
                ),
                fg,
            )));

            // 10. 操作：设置齿轮 + 移除
            let edit_n3 = edit_name.clone();
            let setting_btn = Button::new(format!("cfg-{i}"))
                .xsmall()
                .ghost()
                .icon(IconName::Settings)
                .tooltip("表级高级设置 / 字段条件过滤")
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.start_edit(&edit_n3, window, cx);
                    cx.notify();
                }));
            let setting_btn = if has_override {
                setting_btn.text_color(primary)
            } else {
                setting_btn
            };

            let remove_btn = Button::new(format!("rm-{i}"))
                .xsmall()
                .ghost()
                .icon(IconName::Close)
                .tooltip("从本次同步批次中移除")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_table(&remove_name, false);
                    cx.notify();
                }));

            row_item = row_item.child(
                h_flex()
                    .w(px(52.))
                    .flex_shrink_0()
                    .gap_0p5()
                    .justify_end()
                    .items_center()
                    .child(setting_btn)
                    .child(remove_btn),
            );

            list = list.child(row_item);
        }

        list.into_any_element()
    }

    fn editor_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let some_name = match self.editing.clone() {
            Some(n) => n,
            None => return div().into_any_element(),
        };
        let fg = cx.theme().foreground;
        let muted = cx.theme().muted_foreground;
        let accent = cx.theme().accent;

        let mut cursor_row = h_flex()
            .gap_1()
            .items_center()
            .child(field_label("本表游标", muted));
        let active_cursor = self.ed_cursor.unwrap_or(CursorStart::Full);
        let options: [(CursorStart, &str); 3] = [
            (CursorStart::Full, "全量"),
            (CursorStart::Resume, "续跑"),
            (CursorStart::Custom, "自定义"),
        ];
        for (mode, text) in options {
            let button = Button::new(format!("em-{text}")).xsmall().label(text);
            let button = if active_cursor == mode {
                button.primary()
            } else {
                button.ghost()
            };
            cursor_row = cursor_row.child(button.on_click(cx.listener(
                move |this, _: &ClickEvent, _, cx| {
                    this.ed_cursor = Some(mode);
                    cx.notify();
                },
            )));
        }

        let mut block = v_flex()
            .flex_shrink_0()
            .gap_2()
            .p_3()
            .rounded_md()
            .bg(accent)
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(IconName::Settings).small().text_color(muted))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(fg)
                            .child(format!("表级设置 · {some_name}")),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("ed-cancel")
                            .xsmall()
                            .ghost()
                            .label("取消")
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.editing = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("ed-apply")
                            .xsmall()
                            .primary()
                            .icon(IconName::Check)
                            .label("应用设置")
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.apply_edit(cx);
                                cx.notify();
                            })),
                    ),
            );

        // 1. 其他字段条件过滤 + 字段下拉选择器
        let view_entity = cx.entity().clone();
        let cols_for_menu = self.ed_columns.clone();
        let loading_cols = self.loading_ed_columns;
        let col_btn_label = if loading_cols {
            "加载字段…".to_string()
        } else if cols_for_menu.is_empty() {
            "插入表字段".to_string()
        } else {
            format!("插入表字段 ({})", cols_for_menu.len())
        };

        let col_dropdown = Button::new("ed-col-dropdown")
            .xsmall()
            .outline()
            .dropdown_caret(true)
            .label(col_btn_label)
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                let mut menu = menu.min_w(px(220.)).max_h(px(280.)).scrollable(true);
                if loading_cols {
                    menu = menu.item(PopupMenuItem::new("正在读取表字段…").disabled(true));
                } else if cols_for_menu.is_empty() {
                    menu = menu.item(PopupMenuItem::new("暂无字段信息").disabled(true));
                } else {
                    for col in &cols_for_menu {
                        let col_name = col.name.clone();
                        let col_type = col.column_type.clone();
                        let is_pk = col.is_primary;
                        let snippet = format!("`{col_name}` = ");
                        let ve = view_entity.clone();
                        let label_str = if is_pk {
                            format!("{col_name}  ({col_type} · PK)")
                        } else {
                            format!("{col_name}  ({col_type})")
                        };
                        menu = menu.item(PopupMenuItem::new(label_str).on_click(
                            move |_, window, cx| {
                                let snippet = snippet.clone();
                                ve.update(cx, |this, cx| {
                                    this.insert_filter_snippet(&snippet, window, cx);
                                    cx.notify();
                                });
                            },
                        ));
                    }
                }
                menu
            });

        block = block.child(
            v_flex()
                .gap_1()
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(field_label("字段条件过滤（SQL WHERE 表达式）", muted))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(muted)
                                        .child("如: status = 1 AND is_deleted = 0（留空不过滤）"),
                                ),
                        )
                        .child(col_dropdown),
                )
                .child(Input::new(&self.ed_filter).small().cleanable(true)),
        );

        // 2. 游标模式与起止 ID
        block = block.child(cursor_row);

        if active_cursor == CursorStart::Custom {
            block = block.child(
                h_flex()
                    .gap_2()
                    .items_end()
                    .child(
                        v_flex()
                            .flex_1()
                            .gap_1()
                            .child(field_label("起始 ID（含）", muted))
                            .child(Input::new(&self.ed_start).small()),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .gap_1()
                            .child(field_label("结束 ID（含）", muted))
                            .child(Input::new(&self.ed_end).small()),
                    ),
            );
        }

        let mut tp_row = h_flex()
            .gap_2()
            .items_center()
            .child(field_label("单表并发线程", muted))
            .child(
                div()
                    .w(px(110.))
                    .child(Input::new(&self.ed_table_parallelism).small()),
            );
        for (btn_id, label_txt, val) in [
            ("ed-tp-follow", "跟随全局", ""),
            ("ed-tp-2", "2线程", "2"),
            ("ed-tp-4", "4线程", "4"),
            ("ed-tp-8", "8线程", "8"),
        ] {
            let val_s = val.to_string();
            tp_row = tp_row.child(
                Button::new(btn_id)
                    .xsmall()
                    .ghost()
                    .label(label_txt)
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        set_input(&this.ed_table_parallelism, val_s.clone(), window, cx);
                        cx.notify();
                    })),
            );
        }
        block = block.child(tp_row);

        let opt_row_1 = h_flex()
            .gap_2()
            .items_center()
            .child(
                Button::new("ed-truncate")
                    .xsmall()
                    .outline()
                    .icon(IconName::Delete)
                    .label(match self.ed_truncate {
                        Tri::Follow => "清空目标: 跟随全局",
                        Tri::On => "清空目标: 强制清空(危险)",
                        Tri::Off => "清空目标: 不清空",
                    })
                    .tooltip("设置本表同步前是否 TRUNCATE 清空目标表")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.ed_truncate = this.ed_truncate.next();
                        cx.notify();
                    })),
            )
            .child(
                Button::new("ed-create-tbl")
                    .xsmall()
                    .outline()
                    .label(match self.ed_create_table {
                        Tri::Follow => "自动建表: 跟随全局",
                        Tri::On => "自动建表: 自动创建",
                        Tri::Off => "自动建表: 禁止创建",
                    })
                    .tooltip("目标不存在时是否自动按源结构建表")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.ed_create_table = this.ed_create_table.next();
                        cx.notify();
                    })),
            )
            .child(
                Button::new("ed-continue")
                    .xsmall()
                    .outline()
                    .label(match self.ed_continue_on_error {
                        Tri::Follow => "出错策略: 跟随全局",
                        Tri::On => "出错策略: 跳过继续",
                        Tri::Off => "出错策略: 立即中断",
                    })
                    .tooltip("单表同步出错时是否中断整个任务")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.ed_continue_on_error = this.ed_continue_on_error.next();
                        cx.notify();
                    })),
            );

        let opt_row_2 = h_flex()
            .gap_2()
            .items_center()
            .child(
                Button::new("ed-strip-ai")
                    .xsmall()
                    .outline()
                    .label(match self.ed_strip_auto_increment {
                        Tri::Follow => "自增属性: 跟随全局",
                        Tri::On => "自增属性: 剥离自增",
                        Tri::Off => "自增属性: 保留自增",
                    })
                    .tooltip("建表时是否剥离 AUTO_INCREMENT")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.ed_strip_auto_increment = this.ed_strip_auto_increment.next();
                        cx.notify();
                    })),
            )
            .child(
                Button::new("ed-strip-fk")
                    .xsmall()
                    .outline()
                    .label(match self.ed_strip_foreign_keys {
                        Tri::Follow => "外键约束: 跟随全局",
                        Tri::On => "外键约束: 剥离外键",
                        Tri::Off => "外键约束: 保留外键",
                    })
                    .tooltip("建表时是否剥离外键约束")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.ed_strip_foreign_keys = this.ed_strip_foreign_keys.next();
                        cx.notify();
                    })),
            )
            .child(
                Button::new("ed-map-coll")
                    .xsmall()
                    .outline()
                    .label(match self.ed_map_collation {
                        Tri::Follow => "字符集降级: 跟随全局",
                        Tri::On => "字符集降级: 自动降级",
                        Tri::Off => "字符集降级: 保持原样",
                    })
                    .tooltip("跨版本建表时是否降级 collation")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.ed_map_collation = this.ed_map_collation.next();
                        cx.notify();
                    })),
            );

        block = block.child(
            v_flex()
                .gap_1()
                .child(field_label("单表高级覆盖选项", muted))
                .child(opt_row_1)
                .child(opt_row_2),
        );

        block.into_any_element()
    }

    fn report_block(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        let success = cx.theme().success;
        let warning = cx.theme().warning;
        let info = cx.theme().info;
        let border = cx.theme().border;
        let accent = cx.theme().accent;
        let card_bg = cx.theme().title_bar;
        let fg = cx.theme().foreground;

        let Some(report) = &self.report else {
            return h_flex()
                .gap_2()
                .items_center()
                .child(Icon::new(IconName::CircleAlert).xsmall().text_color(muted))
                .child(label("尚未预检，点击「预检」查看 DDL 与改写明细", muted))
                .into_any_element();
        };

        let mut block = v_flex().gap_1p5();

        // 顶部版本摘要与全局预检告警
        block = block.child(
            h_flex()
                .gap_1()
                .items_center()
                .flex_wrap()
                .child(chip(
                    format!("源 {} → 目标 {}", report.source_version, report.target_version),
                    muted,
                    accent,
                )),
        );
        for c in &report.checks {
            if c.severity == Severity::Ok {
                continue;
            }
            let c_color = match c.severity {
                Severity::Error => danger,
                Severity::Warning => warning,
                _ => muted,
            };
            block = block.child(
                div()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .bg(accent)
                    .text_xs()
                    .text_color(c_color)
                    .child(c.message.clone()),
            );
        }

        for t in &report.tables {
            let tbl_key = t.table.clone();
            let expanded = self.expanded_report_tables.contains(&tbl_key);
            let target_display = if t.table == t.target_table {
                t.table.clone()
            } else {
                format!("{} → {}", t.table, t.target_table)
            };

            let warn_cnt = t
                .checks
                .iter()
                .filter(|c| c.severity == Severity::Warning)
                .count()
                + t.create_table
                    .as_ref()
                    .map(|ct| ct.warnings.len())
                    .unwrap_or(0);
            let rewrite_cnt = t
                .create_table
                .as_ref()
                .map(|ct| ct.changes.len())
                .unwrap_or(0);

            let (color, icon, summary_text) = if !t.syncable {
                let reason = t
                    .checks
                    .iter()
                    .find(|c| c.severity == Severity::Error)
                    .map(|c| c.message.clone())
                    .unwrap_or_else(|| "不可同步".into());
                (danger, IconName::CircleX, format!("{target_display} · {reason}"))
            } else if warn_cnt > 0 {
                (
                    warning,
                    IconName::CircleAlert,
                    format!(
                        "{target_display} · {}{} 行",
                        if t.planned_rows_exact { "" } else { "≈" },
                        human_rows(t.planned_rows)
                    ),
                )
            } else {
                (
                    success,
                    IconName::CircleCheck,
                    format!(
                        "{target_display} · {}{} 行",
                        if t.planned_rows_exact { "" } else { "≈" },
                        human_rows(t.planned_rows)
                    ),
                )
            };

            let mut badges = h_flex().gap_1().items_center().flex_wrap();
            if t.needs_create_table {
                badges = badges.child(chip("新建表", warning, card_bg));
            }
            if !t.alter_sqls.is_empty() {
                badges = badges.child(chip(format!("补{}列", t.alter_sqls.len()), warning, card_bg));
            }
            if rewrite_cnt > 0 {
                badges = badges.child(chip(format!("改写{rewrite_cnt}"), info, card_bg));
            }
            if warn_cnt > 0 {
                badges = badges.child(chip(format!("{warn_cnt}告警"), warning, card_bg));
            }

            let toggle_key = tbl_key.clone();
            let header = v_flex()
                .id(format!("pf-row-{tbl_key}"))
                .gap_1()
                .px_2()
                .py_1p5()
                .rounded_md()
                .bg(accent)
                .cursor_pointer()
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.toggle_report_table(&toggle_key);
                    cx.notify();
                }))
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_start()
                        .child(
                            Icon::new(if expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .xsmall()
                            .text_color(muted),
                        )
                        .child(Icon::new(icon).xsmall().text_color(color))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(color)
                                .child(summary_text),
                        ),
                )
                .child(badges);

            let mut item_box = v_flex().gap_1().child(header);

            if expanded {
                let mut detail = v_flex()
                    .gap_1p5()
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .bg(accent);

                // 1. 检查项 & 告警清单
                let visible_checks: Vec<_> = t
                    .checks
                    .iter()
                    .filter(|c| c.severity != Severity::Ok)
                    .collect();
                if !visible_checks.is_empty() {
                    let mut chk_box = v_flex().gap_0p5().child(field_label("检查与告警", muted));
                    for c in visible_checks {
                        let (badge_txt, c_col) = match c.severity {
                            Severity::Error => ("阻塞", danger),
                            Severity::Warning => ("告警", warning),
                            _ => ("提示", muted),
                        };
                        chk_box = chk_box.child(
                            h_flex()
                                .gap_1()
                                .items_start()
                                .child(chip(badge_txt, c_col, card_bg))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(fg)
                                        .child(c.message.clone()),
                                ),
                        );
                    }
                    detail = detail.child(chk_box);
                }

                // 2. DDL 改写明细
                if let Some(ct) = &t.create_table {
                    if !ct.changes.is_empty() || !ct.warnings.is_empty() {
                        let mut rw_box =
                            v_flex().gap_0p5().child(field_label("建表 DDL 改写明细", muted));
                        for ch in &ct.changes {
                            rw_box = rw_box.child(
                                div()
                                    .text_xs()
                                    .text_color(info)
                                    .child(format!("• {}", ch.detail)),
                            );
                        }
                        for w in &ct.warnings {
                            rw_box = rw_box.child(
                                div()
                                    .text_xs()
                                    .text_color(warning)
                                    .child(format!("⚠ {w}")),
                            );
                        }
                        detail = detail.child(rw_box);
                    }
                }

                // 3. 完整建表 / 补列 DDL 预览 + 复制按钮
                let mut ddl_parts: Vec<String> = Vec::new();
                if t.needs_create_table {
                    if let Some(ct) = &t.create_table {
                        ddl_parts.push(format!("{};", ct.ddl.trim_end_matches(';')));
                    }
                }
                for alter in &t.alter_sqls {
                    ddl_parts.push(format!("{};", alter.trim_end_matches(';')));
                }

                if !ddl_parts.is_empty() {
                    let full_ddl = ddl_parts.join("\n\n");
                    let copy_ddl = full_ddl.clone();
                    let copy_id = format!("copy-pf-ddl-{tbl_key}");
                    detail = detail.child(
                        v_flex()
                            .gap_1()
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .child(field_label(
                                        if t.needs_create_table {
                                            "将执行的建表 DDL"
                                        } else {
                                            "将执行的补列 SQL"
                                        },
                                        muted,
                                    ))
                                    .child(
                                        Button::new(copy_id)
                                            .xsmall()
                                            .ghost()
                                            .icon(IconName::Copy)
                                            .label("复制 DDL")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    copy_ddl.clone(),
                                                ));
                                                this.status =
                                                    Some((true, "已复制 DDL 到剪贴板".into()));
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .id(format!("pf-ddl-code-{tbl_key}"))
                                    .max_h(px(220.))
                                    .overflow_y_scrollbar()
                                    .p_2()
                                    .rounded_sm()
                                    .bg(card_bg)
                                    .text_xs()
                                    .font_family("Menlo")
                                    .text_color(fg)
                                    .child(full_ddl),
                            ),
                    );
                } else if t.checks.iter().all(|c| c.severity == Severity::Ok) {
                    detail = detail.child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child("目标表结构已兼容，无需建表或补列。"),
                    );
                }

                item_box = item_box.child(detail);
            }

            block = block.child(item_box);
        }

        block.into_any_element()
    }

    fn schema_diff_block(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        let success = cx.theme().success;
        let warning = cx.theme().warning;
        let info = cx.theme().info;
        let border = cx.theme().border;
        let accent = cx.theme().accent;
        let card_bg = cx.theme().title_bar;
        let fg = cx.theme().foreground;

        if self.diffing_schema {
            return h_flex()
                .gap_2()
                .items_center()
                .child(Icon::new(IconName::Loader).xsmall().text_color(muted))
                .child(label("正在只读对比源库与目标库表结构…", muted))
                .into_any_element();
        }

        let Some(diff) = &self.schema_diff else {
            return h_flex()
                .gap_2()
                .items_start()
                .child(Icon::new(IconName::Search).xsmall().text_color(muted))
                .child(
                    div()
                        .flex_1()
                        .text_xs()
                        .text_color(muted)
                        .child("点击上方「结构对比」可只读比对列类型、长度收窄、可空性、默认值、索引与触发器差异。"),
                )
                .into_any_element();
        };

        let mut block = v_flex().gap_1p5();

        // 汇总卡片
        let mut all_ddls: Vec<String> = Vec::new();
        for t in &diff.tables {
            if let Some(ct) = &t.suggested_create_ddl {
                all_ddls.push(format!("{};", ct.ddl.trim_end_matches(';')));
            }
            for sql in &t.suggested_alter_sqls {
                all_ddls.push(format!("{};", sql.trim_end_matches(';')));
            }
        }
        let mut summary_row = h_flex()
            .gap_1()
            .items_center()
            .flex_wrap()
            .child(chip(format!("一致 {}", diff.identical_count), success, card_bg))
            .child(chip(
                format!("差异 {}", diff.different_count),
                if diff.different_count > 0 { warning } else { muted },
                card_bg,
            ))
            .child(chip(
                format!("缺表 {}", diff.missing_in_target_count),
                if diff.missing_in_target_count > 0 { danger } else { muted },
                card_bg,
            ));
        if !diff.extra_target_tables.is_empty() {
            summary_row = summary_row.child(chip(
                format!("多表 {}", diff.extra_target_tables.len()),
                info,
                card_bg,
            ));
        }

        let mut summary_card = v_flex()
            .gap_1()
            .p_2()
            .rounded_md()
            .bg(accent)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(mono(
                        format!("{} → {}", diff.source_version, diff.target_version),
                        muted,
                    ))
                    .child(mono(format!("{}ms", diff.elapsed_ms), muted)),
            )
            .child(summary_row);

        if !all_ddls.is_empty() {
            let joined = all_ddls.join("\n\n");
            summary_card = summary_card.child(
                Button::new("copy-all-diff-ddl")
                    .xsmall()
                    .outline()
                    .icon(IconName::Copy)
                    .label(format!("复制全部建议 DDL ({} 条)", all_ddls.len()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(joined.clone()));
                        this.status = Some((true, "已复制全部建议 DDL 到剪贴板".into()));
                        cx.notify();
                    })),
            );
        }
        block = block.child(summary_card);

        if !diff.extra_target_tables.is_empty() {
            block = block.child(
                v_flex()
                    .gap_0p5()
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .bg(accent)
                    .child(field_label("目标库多出的表（源库不存在）", info))
                    .child(
                        div()
                            .text_xs()
                            .text_color(fg)
                            .child(diff.extra_target_tables.join(", ")),
                    ),
            );
        }

        // 逐表差异卡片
        for t in &diff.tables {
            let tbl_key = t.table.clone();
            let expanded = self.expanded_diff_tables.contains(&tbl_key);
            let (status_color, status_label) = match t.status.as_str() {
                "identical" => (success, "一致"),
                "missing_in_target" => (danger, "目标缺表"),
                "missing_in_source" => (danger, "源表缺失"),
                _ => (warning, "有差异"),
            };

            let idx_diffs =
                t.missing_indexes.len() + t.extra_indexes.len() + t.changed_indexes.len();
            let mut meta_parts = Vec::new();
            if t.status == "different" {
                if !t.missing_columns.is_empty() {
                    meta_parts.push(format!("缺{}列", t.missing_columns.len()));
                }
                if !t.extra_columns.is_empty() {
                    meta_parts.push(format!("多{}列", t.extra_columns.len()));
                }
                if !t.changed_columns.is_empty() {
                    meta_parts.push(format!("改{}列", t.changed_columns.len()));
                }
                if idx_diffs > 0 {
                    meta_parts.push(format!("索引{idx_diffs}"));
                }
            } else if t.status == "missing_in_target" {
                meta_parts.push(format!("共 {} 列", t.missing_columns.len()));
            }

            let toggle_key = tbl_key.clone();
            let header = h_flex()
                .id(format!("diff-row-{tbl_key}"))
                .gap_1p5()
                .items_center()
                .px_2()
                .py_1p5()
                .rounded_md()
                .bg(accent)
                .cursor_pointer()
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.toggle_diff_table(&toggle_key);
                    cx.notify();
                }))
                .child(
                    Icon::new(if expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .xsmall()
                    .text_color(muted),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(fg)
                        .child(t.table.clone()),
                )
                .child(chip(status_label, status_color, card_bg));

            let mut item_box = v_flex().gap_1().child(header);
            if !meta_parts.is_empty() && !expanded {
                item_box = item_box.child(
                    div()
                        .pl_5()
                        .text_xs()
                        .text_color(muted)
                        .child(meta_parts.join(" · ")),
                );
            }

            if expanded {
                let mut detail = v_flex()
                    .gap_1p5()
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .bg(accent);

                if t.status == "identical" {
                    detail = detail.child(
                        div()
                            .text_xs()
                            .text_color(success)
                            .child("列定义、索引与触发器均完全一致。"),
                    );
                } else {
                    if t.status == "different" && !t.missing_columns.is_empty() {
                        let mut sec = v_flex().gap_0p5().child(field_label("目标缺失列", warning));
                        for c in &t.missing_columns {
                            sec = sec.child(
                                div().text_xs().text_color(warning).child(format!(
                                    "+ {} ({}, {})",
                                    c.name,
                                    c.column_type,
                                    if c.is_nullable { "NULL" } else { "NOT NULL" }
                                )),
                            );
                        }
                        detail = detail.child(sec);
                    }
                    if !t.extra_columns.is_empty() {
                        let mut sec = v_flex().gap_0p5().child(field_label("目标多出列", info));
                        for c in &t.extra_columns {
                            sec = sec.child(
                                div()
                                    .text_xs()
                                    .text_color(info)
                                    .child(format!("- {} ({})", c.name, c.column_type)),
                            );
                        }
                        detail = detail.child(sec);
                    }
                    if !t.changed_columns.is_empty() {
                        let mut sec = v_flex().gap_1().child(field_label("列定义差异", warning));
                        for cd in &t.changed_columns {
                            let risk_badge = cd.risk.as_deref().map(|r| match r {
                                "narrowed" => ("长度收窄", danger),
                                "not_null_tightened" => ("非空收紧", danger),
                                "type_changed" => ("类型变更", warning),
                                _ => ("差异", warning),
                            });
                            let mut row_head = h_flex()
                                .gap_1()
                                .items_center()
                                .flex_wrap()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(fg)
                                        .child(cd.column.clone()),
                                )
                                .child(chip(cd.changed_fields.join(","), muted, card_bg));
                            if let Some((rt, rc)) = risk_badge {
                                row_head = row_head.child(chip(rt, rc, card_bg));
                            }
                            sec = sec.child(
                                v_flex()
                                    .gap_0p5()
                                    .child(row_head)
                                    .child(
                                        div().text_xs().text_color(muted).child(format!(
                                            "源: {} · {} · def={:?}",
                                            cd.source.column_type,
                                            if cd.source.is_nullable { "NULL" } else { "NOT NULL" },
                                            cd.source.default.as_deref().unwrap_or("NONE"),
                                        )),
                                    )
                                    .child(
                                        div().text_xs().text_color(muted).child(format!(
                                            "目: {} · {} · def={:?}",
                                            cd.target.column_type,
                                            if cd.target.is_nullable { "NULL" } else { "NOT NULL" },
                                            cd.target.default.as_deref().unwrap_or("NONE"),
                                        )),
                                    ),
                            );
                        }
                        detail = detail.child(sec);
                    }
                    if t.status == "different" && idx_diffs > 0 {
                        let mut sec = v_flex().gap_0p5().child(field_label("索引差异", info));
                        for idx in &t.missing_indexes {
                            sec = sec.child(div().text_xs().text_color(warning).child(format!(
                                "+ 缺索引 {} ({}{})",
                                idx.name,
                                if idx.unique { "UNIQUE " } else { "" },
                                idx.columns.join(", ")
                            )));
                        }
                        for idx in &t.extra_indexes {
                            sec = sec.child(div().text_xs().text_color(info).child(format!(
                                "- 多索引 {} ({}{})",
                                idx.name,
                                if idx.unique { "UNIQUE " } else { "" },
                                idx.columns.join(", ")
                            )));
                        }
                        for idx in &t.changed_indexes {
                            sec = sec.child(div().text_xs().text_color(warning).child(format!(
                                "~ 改索引 {}: 源({}{}) → 目({}{})",
                                idx.name,
                                if idx.source.unique { "UNIQUE " } else { "" },
                                idx.source.columns.join(", "),
                                if idx.target.unique { "UNIQUE " } else { "" },
                                idx.target.columns.join(", "),
                            )));
                        }
                        detail = detail.child(sec);
                    }
                    if !t.missing_triggers.is_empty() || !t.extra_triggers.is_empty() {
                        let mut sec = v_flex().gap_0p5().child(field_label("触发器差异", muted));
                        if !t.missing_triggers.is_empty() {
                            sec = sec.child(div().text_xs().text_color(warning).child(format!(
                                "源独有: {}",
                                t.missing_triggers.join(", ")
                            )));
                        }
                        if !t.extra_triggers.is_empty() {
                            sec = sec.child(div().text_xs().text_color(info).child(format!(
                                "目标独有: {}",
                                t.extra_triggers.join(", ")
                            )));
                        }
                        detail = detail.child(sec);
                    }

                    // 建议 DDL（目标缺表改写结果或补列 SQL）
                    let mut ddl_parts = Vec::new();
                    if let Some(ct) = &t.suggested_create_ddl {
                        for ch in &ct.changes {
                            detail = detail.child(
                                div()
                                    .text_xs()
                                    .text_color(info)
                                    .child(format!("• 改写: {}", ch.detail)),
                            );
                        }
                        ddl_parts.push(format!("{};", ct.ddl.trim_end_matches(';')));
                    }
                    for alter in &t.suggested_alter_sqls {
                        ddl_parts.push(format!("{};", alter.trim_end_matches(';')));
                    }
                    if !ddl_parts.is_empty() {
                        let sql_text = ddl_parts.join("\n\n");
                        let copy_sql = sql_text.clone();
                        detail = detail.child(
                            v_flex()
                                .gap_1()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .justify_between()
                                        .child(field_label("建议 DDL", muted))
                                        .child(
                                            Button::new(format!("copy-diff-ddl-{tbl_key}"))
                                                .xsmall()
                                                .ghost()
                                                .icon(IconName::Copy)
                                                .label("复制 SQL")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(copy_sql.clone()),
                                                    );
                                                    this.status = Some((
                                                        true,
                                                        "已复制建议 SQL 到剪贴板".into(),
                                                    ));
                                                    cx.notify();
                                                })),
                                        ),
                                )
                                .child(
                                    div()
                                        .id(format!("diff-ddl-code-{tbl_key}"))
                                        .max_h(px(200.))
                                        .overflow_y_scrollbar()
                                        .p_2()
                                        .rounded_sm()
                                        .bg(card_bg)
                                        .text_xs()
                                        .font_family("Menlo")
                                        .text_color(fg)
                                        .child(sql_text),
                                ),
                        );
                    }
                }

                item_box = item_box.child(detail);
            }

            block = block.child(item_box);
        }

        block.into_any_element()
    }
}
