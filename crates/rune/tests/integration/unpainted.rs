//! `El::unpainted`: a subtree lays out and takes input without painting.
use rune::{Color, Cx, El, Env, Ime, Runtime, TextEdit, TextStyle, col, el, text_input};

#[derive(Default)]
struct S {
    hidden: bool,
    presses: u32,
    draft: TextEdit,
}

fn view(s: &S, _: &mut Cx<S>) -> El {
    col().size(100.0, 100.0).child(
        col().key("panel").size(100.0, 100.0).fill(Color::WHITE).unpainted(s.hidden)
            .child(el().key("button").size(100.0, 40.0).fill(Color::BLACK).on_press(|s: &mut S| s.presses += 1))
            .child(text_input(&s.draft, TextStyle::new(14.0, 400.0)).key("input").w_full().on_edit(|s: &mut S| &mut s.draft)),
    )
}

#[test]
fn an_unpainted_subtree_paints_nothing_but_takes_presses_and_focus() {
    let mut rt = Runtime::new(S::default(), view, (100.0, 100.0), Env::new(false, 1.0));
    rt.frame(0.0);
    assert!(!rt.instances.is_empty(), "painted when not hidden");

    rt.update(|s, _| s.hidden = true);
    rt.frame(1.0);
    assert!(rt.instances.is_empty(), "nothing painted: {} instances", rt.instances.len());

    rt.pointer_down(50.0, 20.0);
    rt.pointer_up(50.0, 20.0);
    rt.frame(1.1);
    assert_eq!(rt.state.presses, 1, "the unpainted button still takes a press");

    rt.pointer_down(50.0, 48.0);
    rt.pointer_up(50.0, 48.0);
    rt.frame(1.2);
    assert!(rt.has_focus(), "the unpainted field still takes focus");
    rt.ime(Ime::Commit("hi".into()));
    rt.frame(1.3);
    assert_eq!(rt.state.draft.text, "hi", "and typing");
}

thread_local! { static LAYER: std::cell::RefCell<Option<El>> = const { std::cell::RefCell::new(None) }; }

fn mirror_view(_: &(), _: &mut Cx<()>) -> El {
    LAYER.with(|l| l.borrow().clone().unwrap())
}

/// A view built for `S`, with its field focused, drawn by a runtime of another state: a mirror.
fn mirrored() {
    let mut draft = TextEdit::default();
    draft.focused = true;
    let field = text_input(&draft, TextStyle::new(14.0, 400.0)).key("input").w_full().on_edit(|s: &mut S| &mut s.draft);
    let layer = col().size(100.0, 100.0).child(field);
    let layer = layer.display_only();
    LAYER.with(|l| *l.borrow_mut() = Some(layer));
    let mut rt = Runtime::new((), mirror_view, (100.0, 100.0), Env::new(false, 1.0));
    rt.frame(0.0);
    rt.ime(Ime::Preedit("a".into(), Some((1, 1)), Vec::new()));
    rt.frame(0.1);
    rt.window_focus(false);
    rt.frame(0.2);
}

#[test]
fn a_display_only_mirror_of_another_states_view_never_edits_its_state() {
    mirrored();
}
