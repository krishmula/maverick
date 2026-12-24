//! The opening view shares the Jobs and Posts tabs' data and Mav's current chat.
use super::*;
use crate::board::Section;
use crate::mav::Loaded;
use crate::outreach::PostsSection;
use jiff::{ToSpan, ZonedDateTime, civil::Date};

#[derive(Clone, Copy)]
enum Destination {
    Jobs(Section),
    Posts(PostsSection),
    Today,
    Sent,
}

fn last_week(today: Date, dates: impl Iterator<Item = Date>) -> [usize; 7] {
    let mut counts = [0; 7];
    for date in dates {
        let age = (today - date).get_days();
        if (0..7).contains(&age) {
            counts[6 - age as usize] += 1;
        }
    }
    counts
}

impl MainView {
    fn visit(&mut self, target: Destination, window: &mut Window, cx: &mut Context<Self>) {
        match target {
            Destination::Jobs(section) => {
                self.show(Showing::Jobs, window, cx);
                self.board
                    .update(cx, |board, cx| board.open_section(section, window, cx));
            }
            Destination::Posts(section) => {
                self.show(Showing::Posts, window, cx);
                self.outreach
                    .update(cx, |posts, cx| posts.open_section(section, window, cx));
            }
            Destination::Today => {
                self.mav.update(cx, |mav, cx| mav.show_today(cx));
                self.show(Showing::Mav, window, cx);
            }
            Destination::Sent => {
                self.show_sent = !self.show_sent;
                cx.notify();
            }
        }
    }

    pub(super) fn dashboard(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let now = ZonedDateTime::now();
        let pacific = now.timestamp().in_tz("America/Los_Angeles").expect("Pacific time");
        let today = pacific.date();
        let board = self.board.read(cx);
        let counts = last_week(today, board.application_dates(cx));
        let (drafted, sent, found) = self
            .outreach
            .read(cx)
            .dashboard_counts(pacific.start_of_day().unwrap().timestamp());
        let needs = board.section_count(Section::NeedsYou, cx);
        let pending = board.pending(cx);
        let errors = board.section_count(Section::Errors, cx);
        let queue = board.section_count(Section::Queue, cx);
        let link = |id: &'static str, name: String, target: Destination, face: Div| {
            let hover = p.accent;
            ui::button(id, name, face.hover(move |face| face.bg(hover)))
                .on_click(cx.listener(move |this, _, window, cx| this.visit(target, window, cx)))
                .into_any_element()
        };
        let panel = || {
            v_flex()
                .flex_1()
                .min_w_0()
                .bg(p.surface)
                .rounded(px(4.))
                .border_1()
                .border_color(p.line)
        };
        let heading = |label: &str| ui::caps(label).px(px(18.)).py(px(12.)).text_color(p.muted);
        let row = |id, title: &'static str, count: usize, target, signal| {
            let color = if count == 0 { p.faint } else { p.signal(signal) };
            link(
                id,
                format!("{title} · {count}"),
                target,
                h_flex()
                    .gap(px(12.))
                    .px(px(18.))
                    .py(px(9.))
                    .border_t_1()
                    .border_color(p.line)
                    .child(ui::square(color))
                    .child(ui::serif(title).flex_1().text_size(px(16.)))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(color)
                            .child(count.to_string()),
                    )
                    .child(div().text_color(p.faint).child("›")),
            )
        };
        use Destination::{Jobs, Posts};
        let attention = panel()
            .child(heading("Needs attention"))
            .child(row(
                "dashboard-needs",
                "Needs You",
                needs,
                Jobs(Section::NeedsYou),
                Signal::Yours,
            ))
            .child(row(
                "dashboard-pending",
                "Pending",
                pending,
                Jobs(Section::Pending),
                Signal::Yours,
            ))
            .child(row(
                "dashboard-drafts",
                "Hiring post drafts",
                drafted,
                Posts(PostsSection::Drafted),
                Signal::Model,
            ))
            .child(row(
                "dashboard-errors",
                "Errors",
                errors,
                Jobs(Section::Errors),
                Signal::Failed,
            ))
            .child(row(
                "dashboard-queue",
                "Queue",
                queue,
                Jobs(Section::Queue),
                Signal::Model,
            ));

        let mav = self.mav.read(cx);
        let line = |title: String, detail: String| {
            h_flex()
                .gap(px(10.))
                .py(px(3.))
                .child(ui::serif(title).min_w_0().flex_1().truncate())
                .child(
                    div()
                        .max_w(px(210.))
                        .truncate()
                        .text_xs()
                        .text_color(p.muted)
                        .child(detail),
                )
        };
        let mut agenda = v_flex()
            .border_t_1()
            .border_color(p.line)
            .px(px(18.))
            .py(px(10.))
            .gap(px(4.));
        agenda = match mav.loaded() {
            Loaded::Loading | Loaded::Not => agenda.child(ui::serif("Reading calendar and TickTick…")),
            Loaded::Failed(error) => agenda.child(ui::serif(format!(
                "Could not load your day. {error} Open Mav to retry."
            ))),
            Loaded::Ready { seen, .. } => {
                let events = seen.events.iter().filter(|event| {
                    event.touches(now.date())
                        && !matches!(&event.span, maverick_core::calendar::Span::At(_, end) if end <= &now)
                });
                let tasks = maverick_core::ticktick::Agenda::from_entries(&seen.tasks, &now);
                let remaining = events.clone().count();
                let mut list = agenda.child(ui::caps(format!("Calendar · {remaining} remaining")).text_color(p.muted));
                if remaining == 0 {
                    list = list.child(ui::serif(if seen.profiles.is_empty() {
                        "No Google profile connected"
                    } else {
                        "Nothing else scheduled"
                    }));
                }
                for event in events.take(3) {
                    list = list.child(line(
                        event.title.clone(),
                        format!("{} · {}", event.hours(), event.profile),
                    ));
                }
                let total = tasks.overdue.len() + tasks.today.len();
                list = list.child(
                    ui::caps(format!("TickTick · {total} due · {} overdue", tasks.overdue.len()))
                        .mt(px(8.))
                        .text_color(p.muted),
                );
                if total == 0 {
                    list = list.child(ui::serif("No tasks due"));
                }
                for task in tasks.overdue.iter().chain(&tasks.today).take(3) {
                    list = list.child(line(task.title.clone(), task.when()));
                }
                list
            }
        };
        let schedule = link(
            "dashboard-today",
            "Open today in Mav".into(),
            Destination::Today,
            panel()
                .child(
                    h_flex()
                        .justify_between()
                        .pr(px(18.))
                        .child(heading("Today · local time"))
                        .child(ui::caps("Open Mav ›").text_color(p.muted)),
                )
                .child(agenda),
        );
        let peak = counts.iter().copied().max().unwrap().max(1);
        let bars =
            h_flex()
                .items_end()
                .gap(px(8.))
                .px(px(18.))
                .pb(px(14.))
                .children(counts.into_iter().enumerate().map(|(i, n)| {
                    let date = today.checked_sub((6 - i as i64).days()).unwrap();
                    v_flex()
                        .flex_1()
                        .items_center()
                        .gap(px(4.))
                        .child(n.to_string())
                        .child(
                            div()
                                .w_full()
                                .h(px((42. * n as f32 / peak as f32).max(2.)))
                                .bg(if n == 0 { p.line } else { p.signal(Signal::Done) }),
                        )
                        .child(ui::caps(date.strftime("%a").to_string()).text_color(p.muted))
                }));
        let total = counts.iter().sum::<usize>();
        let trend = link(
            "dashboard-applications",
            format!("Applications · {total} in seven days"),
            Jobs(Section::Submitted),
            panel()
                .child(heading(&format!(
                    "Applications · {} today · {total} in 7 days · PT",
                    counts[6]
                )))
                .child(bars),
        );
        let details = v_flex()
            .px(px(18.))
            .pb(px(10.))
            .children(sent.is_empty().then(|| ui::serif("No LinkedIn messages sent today.")))
            .children(
                sent.iter()
                    .map(|row| line(row.draft.person.clone(), row.company.clone())),
            );
        let progress = panel()
            .child(heading(&format!("{} · Pacific time", today.strftime("%b %-d"))))
            .child(row(
                "dashboard-sent",
                "LinkedIn messages sent",
                sent.len(),
                Destination::Sent,
                Signal::Done,
            ))
            .children(self.show_sent.then_some(details))
            .child(row(
                "dashboard-found",
                "New hiring posts",
                found,
                Posts(PostsSection::Found),
                Signal::Done,
            ));
        let pair = || h_flex().items_stretch().gap(px(16.)).w_full().flex_none();
        v_flex()
            .id("dashboard")
            .size_full()
            .min_h_0()
            .overflow_y_scroll()
            .items_center()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(1060.))
                    .p(px(24.))
                    .gap(px(16.))
                    .flex_none()
                    .child(
                        h_flex()
                            .justify_between()
                            .child(
                                ui::serif(now.strftime("%A, %B %-d").to_string())
                                    .text_size(px(30.))
                                    .line_height(px(36.)),
                            )
                            .child(
                                ui::button(
                                    "refresh-dashboard",
                                    "Refresh agenda",
                                    ui::quiet_face("refresh agenda", p),
                                )
                                .on_click(cx.listener(|this, _, _, cx| this.mav.update(cx, |mav, cx| mav.load(cx)))),
                            ),
                    )
                    .child(
                        h_flex()
                            .bg(p.surface)
                            .border_1()
                            .border_color(p.line)
                            .rounded(px(4.))
                            .pl(px(18.))
                            .child(ui::boxed("Mav", p.signal(Signal::Model)))
                            .child(div().flex_1().min_w_0().child(mav.composer(p))),
                    )
                    .child(pair().child(attention).child(schedule))
                    .child(pair().child(trend).child(progress)),
            )
            .into_any_element()
    }
}

#[test]
fn seven_days_end_today_and_exclude_future_applications() {
    let today = Date::constant(2026, 1, 2);
    let dates = [-7, -6, -1, 0, 0, 1].map(|offset: i64| today.checked_add(offset.days()).unwrap());
    assert_eq!(last_week(today, dates.into_iter()), [1, 0, 0, 0, 0, 1, 2]);
}
