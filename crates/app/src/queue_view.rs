use super::*;

impl AppView {
    pub(super) fn queue_panel(&self, cx: &mut Context<Self>) -> Div {
        let p = self.palette(cx);
        let n = self.queue.items.len();
        div()
            .w_full()
            .max_w(px(576.))
            .flex_none()
            .min_w(px(0.))
            .rounded_md()
            .border_1()
            .bg(rgb(p.card))
            .border_color(rgb(p.border))
            .p_2()
            .text_size(px(12.))
            .text_color(rgb(p.text))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .pb_1()
                    .border_b_1()
                    .border_color(rgb(p.border))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(p.text))
                            .child(format!("任务队列 · {n}")),
                    )
                    .child(div().flex_grow(1.))
                    .when(
                        self.queue
                            .items
                            .iter()
                            .any(|it| matches!(it.status, Status::Done(_))),
                        |row| {
                            row.child(
                                div()
                                    .id("queue-clear-finished")
                                    .cursor_pointer()
                                    .text_color(rgb(p.teal))
                                    .hover(|h| h.text_color(rgb(p.teal_dark)))
                                    .child("清除已完成")
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.clear_finished(cx);
                                    })),
                            )
                        },
                    )
                    .when(self.queue.running().is_none(), |row| {
                        row.child(
                            div()
                                .id("queue-clear-all")
                                .cursor_pointer()
                                .text_color(rgb(p.red))
                                .hover(|h| h.text_color(rgb(p.text_dim)))
                                .child("清空队列")
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.clear_queue(cx);
                                })),
                        )
                    }),
            )
            .child(
                div()
                    .id("queue-scroll")
                    .max_h(px(160.))
                    .overflow_y_scroll()
                    .mt_1()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(
                        self.queue
                            .items
                            .iter()
                            .enumerate()
                            .map(|(idx, item)| self.queue_row(item, idx, cx)),
                    ),
            )
    }

    fn queue_row(&self, item: &Item, idx: usize, cx: &mut Context<Self>) -> Div {
        let p = self.palette(cx);
        let id = item.id;
        let is_running = item.status == Status::Running;
        let (status_label, status_color) = match &item.status {
            Status::Pending => ("等待中", p.text_dim),
            Status::Running => ("进行中", p.teal),
            Status::Done(_) => ("已完成", p.teal),
            Status::Failed(_) => ("失败", p.red),
            Status::Cancelled => ("已取消", p.text_dim),
        };
        let name = file_label(Some(&item.input), "");
        div()
            .flex_none()
            .h(px(34.))
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .rounded_sm()
            .when(is_running, |r| {
                r.bg(rgb(p.teal_soft))
                    .border_1()
                    .border_color(rgb(p.teal_border))
            })
            .child(
                div()
                    .text_color(rgb(p.text_dim))
                    .min_w(px(16.))
                    .child(format!("{}", idx + 1)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .text_color(rgb(if is_running { p.text } else { p.text_dim }))
                    .child(name),
            )
            .when(is_running, |r| {
                r.child(
                    div()
                        .flex_none()
                        .min_w(px(80.))
                        .text_color(rgb(p.teal))
                        .truncate()
                        .child(format!(
                            "{:.0}% · {}",
                            item.progress * 100.,
                            if item.stage.is_empty() {
                                "处理中"
                            } else {
                                &item.stage
                            }
                        )),
                )
            })
            .when(!is_running, |r| {
                r.child(
                    div()
                        .flex_none()
                        .min_w(px(36.))
                        .text_color(rgb(status_color))
                        .child(status_label),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when(matches!(item.status, Status::Done(_)), |b| {
                        b.child(
                            div()
                                .id(("queue-reveal", id))
                                .cursor_pointer()
                                .text_color(rgb(p.teal))
                                .child("显示文件")
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, _| {
                                    this.reveal_item(id);
                                })),
                        )
                    })
                    .when(
                        matches!(item.status, Status::Failed(_) | Status::Cancelled),
                        |b| {
                            b.child(
                                div()
                                    .id(("queue-retry", id))
                                    .cursor_pointer()
                                    .text_color(rgb(p.teal))
                                    .child("重新排队")
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        this.retry_item(id, cx);
                                    })),
                            )
                        },
                    )
                    .when(matches!(item.status, Status::Failed(_)), |b| {
                        b.child(
                            div()
                                .id(("queue-error", id))
                                .cursor_pointer()
                                .text_color(rgb(p.red))
                                .child("详情")
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.show_error(id, cx);
                                })),
                        )
                    })
                    .when(!is_running, |b| {
                        b.child(
                            div()
                                .id(("queue-remove", id))
                                .cursor_pointer()
                                .text_color(rgb(p.text_dim))
                                .hover(|h| h.text_color(rgb(p.red)))
                                .child("移除")
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.remove_item(id, cx);
                                })),
                        )
                    }),
            )
    }
}
