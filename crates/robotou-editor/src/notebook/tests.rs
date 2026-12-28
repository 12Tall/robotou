use super::*;
use robotou_core::Request;
use std::time::{Duration, Instant};

fn test_pane(cells: Value) -> (tempfile::TempDir, EditorPane) {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("工作 test.IPYNB");
    let doc = json!({"nbformat":4,"nbformat_minor":5,"metadata":{"language_info":{"name":"python"},"unknown":"ok"},"cells":cells});
    std::fs::write(&file, doc.to_string()).unwrap();
    let mut pane = EditorPane::new();
    pane.open(&file).unwrap();
    (tmp, pane)
}

fn code(s: &str) -> Value {
    json!({"cell_type":"code","id":s.len().to_string(),"metadata":{},"source":s,"outputs":[],"execution_count":null})
}
fn key(pane: &mut EditorPane, code: KeyCode) {
    pane.handle_key(KeyEvent::new(code, KeyModifiers::NONE), &mut Ctx::new());
}
fn screen(p: &mut EditorPane, w: u16, h: u16) -> String {
    let area = Rect::new(0, 0, w, h);
    let mut buf = Screen::empty(area);
    p.render(area, &mut buf, true, &mut vec![]);
    buf.content().iter().map(|c| c.symbol()).collect()
}
fn ask(p: &mut EditorPane, id: &str) -> Vec<String> {
    let mut ctx = Ctx::new();
    assert!(p.run_command(id, &[], &mut ctx));
    let Request::Confirm(mut confirm) = ctx.take_requests().pop().unwrap() else {
        panic!("no confirmation");
    };
    assert_eq!(confirm.command.as_str(), id);
    confirm.args.push(robotou_core::CONFIRMED.into());
    confirm.args
}
fn run(p: &mut EditorPane, id: &str) {
    let args = ask(p, id);
    assert!(p.run_command(id, &args, &mut Ctx::new()));
    assert!(p.book().unwrap().running.is_some());
}
fn settle(p: &mut EditorPane) {
    let end = Instant::now() + Duration::from_secs(10);
    while p.book().unwrap().running.is_some() {
        p.tick_ctx(&mut Ctx::new());
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(5));
    }
}
fn result(p: &EditorPane) -> Value {
    serde_json::from_str(&p.active_buffer().unwrap().rope.to_string()).unwrap()
}

#[test]
fn ipynb_preserves_state_captures_output_and_stops_at_error() {
    let (tmp, mut p) = test_pane(json!([
        code("n = 40\nprint('hello')"),
        code("import sys\nprint('warn',file=sys.stderr)\nn+2"),
        code("1/0"),
        code("open('unexpected','w')")
    ]));
    run(&mut p, "notebook.all");
    settle(&mut p);
    let doc = result(&p);
    assert_eq!(doc["cells"][0]["outputs"][0]["text"], "hello\n");
    assert_eq!(doc["cells"][1]["outputs"][0]["name"], "stderr");
    assert_eq!(doc["cells"][1]["outputs"][1]["data"]["text/plain"], "42");
    assert_eq!(doc["cells"][2]["outputs"][0]["ename"], "ZeroDivisionError");
    assert!(doc["cells"][3]["execution_count"].is_null());
    assert!(!tmp.path().join("unexpected").exists());
    key(&mut p, KeyCode::Up);
    run(&mut p, "notebook.run");
    settle(&mut p);
    assert_eq!(result(&p)["cells"][1]["execution_count"], 4);
    assert_eq!(
        result(&p)["cells"][1]["outputs"][1]["data"]["text/plain"],
        "42"
    );
    key(&mut p, KeyCode::Char('x'));
    run(&mut p, "notebook.run");
    settle(&mut p);
    assert_eq!(result(&p)["cells"][1]["outputs"][1]["ename"], "NameError");
}

#[test]
fn ipynb_stale_confirmation_remote_and_changed_draft_never_run() {
    let (_tmp, mut p) = test_pane(json!([code("7"), code("123")]));
    let args = ask(&mut p, "notebook.run");
    key(&mut p, KeyCode::Down);
    p.run_command("notebook.run", &args, &mut Ctx::new());
    assert!(p.book().unwrap().kernel.is_none());
    p.buffers[0].remote_copy = true;
    let mut ctx = Ctx::new();
    p.run_command("notebook.all", &[], &mut ctx);
    assert!(matches!(
        ctx.take_requests().as_slice(),
        [Request::Notify(_)]
    ));
    p.buffers[0].remote_copy = false;
    run(&mut p, "notebook.all");
    p.buffers[0]
        .replace_text(&json!({"cells":[],"nbformat":4}).to_string())
        .unwrap();
    p.tick_ctx(&mut Ctx::new());
    assert!(p.book().unwrap().kernel.is_none());
    assert_eq!(result(&p)["cells"], json!([]));
}

#[test]
fn ipynb_interruption_and_duplicate_run_leave_document_untouched() {
    let (_tmp, mut p) = test_pane(json!([code("import time; time.sleep(30)")]));
    run(&mut p, "notebook.run");
    let mut ctx = Ctx::new();
    p.run_command("notebook.all", &[], &mut ctx);
    assert!(matches!(
        ctx.take_requests().as_slice(),
        [Request::Notify(_)]
    ));
    key(&mut p, KeyCode::Esc);
    assert!(p.book().unwrap().kernel.is_none());
    assert!(!p.buffers[0].dirty());
}

#[test]
fn ipynb_edit_insert_remove_undo_and_json_view() {
    let (_tmp, mut p) = test_pane(json!([]));
    assert!(screen(&mut p, 60, 12).contains("Empty notebook"));
    key(&mut p, KeyCode::Char('m'));
    p.popup_paste("# Hello", &mut Ctx::new());
    key(&mut p, KeyCode::Esc);
    key(&mut p, KeyCode::Char('n'));
    key(&mut p, KeyCode::Char('3'));
    key(&mut p, KeyCode::Esc);
    assert!(screen(&mut p, 60, 12).contains("Hello"));
    let doc = result(&p);
    assert_eq!(doc["cells"][0]["source"], "# Hello");
    assert_eq!(doc["cells"][1]["source"], "3");
    assert_ne!(doc["cells"][0]["id"], doc["cells"][1]["id"]);
    let args = ask(&mut p, "notebook.delete");
    p.run_command("notebook.delete", &args, &mut Ctx::new());
    assert_eq!(result(&p)["cells"].as_array().unwrap().len(), 1);
    p.run_command("editor.undo", &[], &mut Ctx::new());
    assert_eq!(result(&p), doc);
    key(&mut p, KeyCode::Char('s'));
    assert!(screen(&mut p, 70, 25).contains("cell_type"));
    key(&mut p, KeyCode::Esc);
    assert!(!p.book().unwrap().raw);
}

#[test]
fn ipynb_render_narrow_unicode_image_and_mouse_selection() {
    use base64::Engine;
    let mut png = std::io::Cursor::new(Vec::new());
    image::RgbImage::new(3, 3)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let data = base64::engine::general_purpose::STANDARD.encode(png.get_ref());
    let (_tmp, mut p) = test_pane(json!([
        {"cell_type":"markdown","source":["# Test\n","中文🍵"],"metadata":{}},
        {"cell_type":"code","source":["print('世界')"],"execution_count":9,
            "outputs":[{"output_type":"display_data","data":{"image/png":data}},
            {"output_type":"stream","name":"stdout","text":["result\n","\u{1b}[31mdone"]}]}]));
    for width in [1, 2, 3, 5, 10, 24] {
        screen(&mut p, width, 8);
    }
    let s = screen(&mut p, 72, 30);
    assert!(
        s.contains("In [9]") && s.contains('▀') && s.contains("done") && !s.contains("[31m"),
        "{s}"
    );
    let ev = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 2,
        row: 6,
        modifiers: KeyModifiers::NONE,
    };
    p.handle_mouse(ev, &mut Ctx::new());
    assert_eq!(p.book().unwrap().selected, 1);
    let mut ctx = Ctx::new();
    p.handle_mouse(MouseEvent { row: 1, ..ev }, &mut ctx);
    assert!(matches!(
        ctx.take_requests().as_slice(),
        [Request::Confirm(_)]
    ));
    assert!(!p.buffers[0].dirty());
}

#[test]
fn ipynb_blank_file_first_edit_creates_nbformat_but_invalid_json_stays_raw() {
    let mut pane = EditorPane::new();
    pane.insert_after_active(Buffer::from_text(Some("new.ipynb".into()), ""));
    assert!(!pane.buffers[0].dirty());
    key(&mut pane, KeyCode::Char('n'));
    pane.popup_paste("1+2", &mut Ctx::new());
    key(&mut pane, KeyCode::Esc);
    let doc = result(&pane);
    assert_eq!(doc["nbformat"], 4);
    assert_eq!(doc["cells"][0]["source"], "1+2");
    assert!(doc["cells"][0]["id"].is_string());
    pane.insert_after_active(Buffer::from_text(Some("bad.ipynb".into()), "{oops"));
    assert!(pane.book().is_none());
    assert!(screen(&mut pane, 60, 12).contains("{oops"));
}

#[test]
fn ipynb_non_python_is_viewable_and_never_run_as_python() {
    let mut p = EditorPane::new();
    let data =
        json!({"nbformat":4,"cells":[code("1:5")],"metadata":{"kernelspec":{"language":"R"}}});
    p.insert_after_active(Buffer::from_text(
        Some("stats.ipynb".into()),
        &data.to_string(),
    ));
    assert!(screen(&mut p, 60, 10).contains("1:5"));
    let mut ctx = Ctx::new();
    p.run_command("notebook.run", &[], &mut ctx);
    assert!(matches!(
        ctx.take_requests().as_slice(),
        [Request::Notify(_)]
    ));
    assert!(p.book().unwrap().kernel.is_none());
}

#[test]
fn kernel_picker_persists_language_without_changing_code_or_starting_it() {
    let (_temp, mut p) = test_pane(json!([code("1+2")]));
    let initial = result(&p);
    key(&mut p, KeyCode::Char('l'));
    key(&mut p, KeyCode::Right);
    assert!(screen(&mut p, 80, 12).contains("[JX]"));
    key(&mut p, KeyCode::Esc);
    assert!(!p.buffers[0].dirty());
    key(&mut p, KeyCode::Char('l'));
    key(&mut p, KeyCode::Right);
    key(&mut p, KeyCode::Enter);
    let after = result(&p);
    assert_eq!(after["cells"], initial["cells"]);
    assert_eq!(after["metadata"]["unknown"], "ok");
    assert_eq!(after["metadata"]["kernelspec"]["name"], "jx");
    assert_eq!(after["metadata"]["language_info"]["file_extension"], ".jx");
    assert!(p.book().unwrap().kernel.is_none());
    assert_eq!(p.book().unwrap().engine(), Some(Engine::Jx));
    p.run_command("editor.undo", &[], &mut Ctx::new());
    p.tick_ctx(&mut Ctx::new());
    assert_eq!(result(&p), initial);
}

#[cfg(unix)]
#[test]
#[ignore = "requires jx on PATH or a local ROBOTOU_JX executable"]
fn real_jx_kernel_retains_multiline_functions_and_reports_diagnostics() {
    let (_temp, mut p) = test_pane(json!([
        code("let n: i32 = 21\nfn twice(x: i32): i32 {\n    return x * 2\n}"),
        code("twice(n)"),
        code("unknown_jx_name\nprint(777)"),
        code("print(999)")
    ]));
    p.run_command("notebook.jx", &[], &mut Ctx::new());
    run(&mut p, "notebook.all");
    settle(&mut p);
    let doc = result(&p);
    let cells = &doc["cells"];
    assert_eq!(cells[1]["outputs"][0]["text"], "42\n", "{doc}");
    assert_eq!(cells[1]["execution_count"], 2);
    assert_eq!(cells[2]["outputs"][0]["output_type"], "error");
    assert!(cells[2]["outputs"][0]["evalue"]
        .as_str()
        .unwrap()
        .contains("unknown_jx_name"));
    assert!(cells[3]["execution_count"].is_null());
    key(&mut p, KeyCode::Up);
    run(&mut p, "notebook.run");
    settle(&mut p);
    assert_eq!(result(&p)["cells"][1]["outputs"][0]["text"], "42\n");
    assert_eq!(result(&p)["cells"][1]["execution_count"], 4);
    assert!(p.book().unwrap().kernel.is_some());
    p.run_command("notebook.node", &[], &mut Ctx::new());
    assert!(p.book().unwrap().kernel.is_none());
}

#[cfg(unix)]
#[test]
#[ignore = "requires jx on PATH or a local ROBOTOU_JX executable"]
fn real_jx_incomplete_cell_cannot_consume_the_next_one() {
    let (_temp, mut p) = test_pane(json!([code("fn f(a:i32): i32 {"), code("print(123)")]));
    p.run_command("notebook.jx", &[], &mut Ctx::new());
    run(&mut p, "notebook.all");
    settle(&mut p);
    let doc = result(&p);
    assert_eq!(doc["cells"][0]["outputs"][0]["output_type"], "error");
    assert!(p.book().unwrap().kernel.is_none());
    assert!(doc["cells"][1]["execution_count"].is_null());
    key(&mut p, KeyCode::Down);
    run(&mut p, "notebook.run");
    settle(&mut p);
    assert_eq!(result(&p)["cells"][1]["outputs"][0]["text"], "123\n");
}

#[test]
#[ignore = "requires Node.js"]
fn real_node_kernel_preserves_bindings_and_awaits_promises() {
    let (_temp, mut p) = test_pane(json!([
        code("const nums = [2, 3, 7];"),
        code("console.log('你好'); Promise.resolve(nums.reduce((x, y) => x * y))"),
        code("throw new Error('expected')"),
        code("123")
    ]));
    p.run_command("notebook.node", &[], &mut Ctx::new());
    run(&mut p, "notebook.all");
    settle(&mut p);
    let doc = result(&p);
    let cells = &doc["cells"];
    assert_eq!(cells[1]["outputs"][0]["text"], "你好\n", "{doc}");
    assert_eq!(cells[1]["outputs"][1]["data"]["text/plain"], "42");
    assert_eq!(cells[2]["outputs"][0]["evalue"], "expected");
    assert!(cells[3]["execution_count"].is_null());
}

#[cfg(unix)]
#[test]
#[ignore = "requires JX, Node.js and Python 3"]
fn real_notebook_examples_match_saved_results_in_fresh_sessions() {
    for (source, engine) in [
        (include_str!("../../../../examples/jx.ipynb"), Engine::Jx),
        (
            include_str!("../../../../examples/node.ipynb"),
            Engine::Node,
        ),
        (
            include_str!("../../../../examples/notebook.ipynb"),
            Engine::Python,
        ),
    ] {
        let mut doc: Value = serde_json::from_str(source).unwrap();
        let expected = doc.clone();
        for cell in doc["cells"].as_array_mut().unwrap() {
            if cell["cell_type"] == "code" {
                cell["outputs"] = json!([]);
                cell["execution_count"] = Value::Null;
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let mut p = EditorPane::new();
        p.insert_after_active(Buffer::from_text(
            Some(tmp.path().join("sample.ipynb")),
            &doc.to_string(),
        ));
        assert_eq!(p.book().unwrap().engine(), Some(engine));
        run(&mut p, "notebook.all");
        settle(&mut p);
        assert_eq!(result(&p), expected);
    }
}
