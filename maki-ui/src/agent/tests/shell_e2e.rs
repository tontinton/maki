//! The `!` lines of a tab whose session runs in this process, from the key to the model.

use maki_protocol::{ShellUpdate, ToolStatus};

use super::*;

const LINE: &str = "! echo hi";
const OUTPUT: &str = "echo hi\nhi";
const ENDLESS: &str = "! echo up; sleep 1000";
const NOT_A_LINE: &str = "Enter on a shell line runs it";
const OUTLIVES: &str = "a command outlives its session";

/// Types `line`, and does what the event loop does about it.
fn run_line(app: &mut App, handles: &TabSession, line: &str) {
    for action in type_line(app, line) {
        let Action::ShellCommand {
            id,
            line,
            command,
            visible,
        } = action
        else {
            panic!("{NOT_A_LINE}");
        };
        handles.queue.run_shell(id, line, command, visible);
    }
}

fn hear_until(app: &mut App, handles: &mut TabSession, is_last: impl Fn(&HostUpdate) -> bool) {
    let mut notifications = RunNotificationState::default();
    loop {
        let update = wait_next(&mut handles.host_rx, LONG_TIMEOUT).expect(HOST_SILENT);
        let is_over = is_last(&update);
        follow_host(app, &handles.queue, &mut notifications, update);
        if is_over {
            break;
        }
    }
    app.main_chat().flush();
}

fn is_shell(update: &HostUpdate, pick: impl Fn(&ShellUpdate) -> bool) -> bool {
    is_told(
        update,
        |event| matches!(event, SessionEvent::Shell { update, .. } if pick(update)),
    )
}

fn prints(update: &HostUpdate) -> bool {
    is_shell(update, |update| {
        matches!(update, ShellUpdate::Output { .. })
    })
}

fn ends(update: &HostUpdate) -> bool {
    is_shell(update, |update| matches!(update, ShellUpdate::Ended(_)))
}

#[test]
fn a_shell_line_shows_once_and_goes_with_the_next_prompt() {
    let mut world = world([Step::new(answer(FIRST_ANSWER)).streaming(FIRST_ANSWER)]);
    let mut app = tab_of(&world);
    run_line(&mut app, &world.handles, LINE);
    hear_until(&mut app, &mut world.handles, ends);

    submit(&mut app, FIRST_PROMPT, Vec::new());
    assert_eq!(world.next_request().prompts(), [LINE, FIRST_PROMPT]);
    hear_until(&mut app, &mut world.handles, is_nth_end(1));

    let shown = [LINE, OUTPUT, FIRST_PROMPT, FIRST_ANSWER];
    assert_eq!(texts(&mut app), shown);
    app.redraw();
    assert_eq!(texts(&mut app), shown);
}

#[test]
fn esc_stops_a_shell_line_beside_a_run() {
    let mut world = world([Step::stuck()]);
    let mut app = tab_of(&world);
    submit(&mut app, FIRST_PROMPT, Vec::new());
    let _ = world.next_request();
    run_line(&mut app, &world.handles, ENDLESS);
    hear_until(&mut app, &mut world.handles, prints);

    esc(&mut app, &world.handles);
    hear_until(&mut app, &mut world.handles, ends);
    let ended = app.told().shells[0].ended.as_ref();
    assert_eq!(ended.map(|end| &end.status), Some(&ToolStatus::Cancelled));
}

#[test]
fn a_new_session_ends_the_shell_lines_of_the_last() {
    let mut world = world([]);
    let mut app = test_app();
    let left = load_blank(&mut app, &mut world.handles);
    run_line(&mut app, &world.handles, ENDLESS);
    hear_until(&mut app, &mut world.handles, prints);

    load_blank(&mut app, &mut world.handles);
    let let_go = world.handles.leaving(left).expect(NOT_LEAVING);
    let ended = runtime().block_on(async { timeout(LONG_TIMEOUT, let_go.cancelled()).await });
    assert!(ended.is_ok(), "{OUTLIVES}");
}
