//! The window driven as a person would: keys and clicks on sample states.

use rune::{Env, Runtime};

use crate::{Ui, shell};

type Window = Runtime<Ui>;

fn window(scene: fn(&mut Ui)) -> Window {
    let mut ui = Ui::new();
    ui.sample = true;
    scene(&mut ui);
    let mut window = Runtime::new(ui, shell::view, (940.0, 660.0), Env::new(false, 1.0));
    window.frame(0.0);
    window
}

fn shows(window: &Window, words: &str) -> bool {
    window.accessibility_json().to_string().contains(words)
}

#[test]
fn a_failed_start_says_why_on_every_page_and_offers_another_try() {
    let mut w = window(crate::scene_couldnt_start);
    for page in ["overview", "this-computer"] {
        w.click(page);
        w.frame(0.0);
        assert!(shows(&w, "Otherdesk couldn't start"), "{page}");
        assert!(shows(&w, "Another copy of Otherdesk is already running"), "{page}");
        assert!(w.find("retry").is_some() && w.find("failed/logs").is_some());
    }
}

#[test]
fn logs_and_diagnostics_are_under_this_computer() {
    let w = window(crate::scene_this_computer);
    assert!(shows(&w, "Open logs") && shows(&w, "Copy diagnostics"));
}
