bundle = gzip.decompress(bundle).decode()

def evaluate(script, callback=None):
    view.evaluate_javascript(script, -1, None, None, None, callback, None)


def save(_, result):
    data = json.loads(result.get_js_value().to_string())
    answer = persist(data)
    if answer[0]:
        window.set_title(data["title"].strip() + " · Robotou")
    evaluate("window.savedMemo(..." + json.dumps(answer) + ")")


def close(*_):
    def confirm(web, result, _):
        if web.evaluate_javascript_finish(result).to_boolean():
            dialog = Gtk.MessageDialog(transient_for=window, modal=True, message_type=Gtk.MessageType.QUESTION,
                                       text=tr("Discard unsaved changes?", "放弃尚未保存的更改？"))
            dialog.add_button(tr("Keep editing", "继续编辑"), Gtk.ResponseType.CANCEL)
            dialog.add_button(tr("Discard", "放弃修改"), Gtk.ResponseType.YES)
            dialog.set_default_response(Gtk.ResponseType.CANCEL)
            response = dialog.run()
            dialog.destroy()
            if response != Gtk.ResponseType.YES:
                return
        window.destroy()

    evaluate("!!window.memoDirty", confirm)
    return True


def loaded(web, status):
    if status != WebKit2.LoadEvent.FINISHED:
        return
    title, body = current_note()
    if title:
        window.set_title(title + " · Robotou")
    evaluate("window.startMemo(" + json.dumps(dict(title=title, body=body, zh=config["zh"])) + ")")


window = Gtk.Window(title=tr("New memo", "新建备忘录") + " · Robotou")
window.set_default_size(900, 640)
window.set_position(Gtk.WindowPosition.CENTER)
window.connect("delete-event", close)
window.connect("destroy", lambda *_: Gtk.main_quit())
view = WebKit2.WebView.new_with_context(WebKit2.WebContext.new_ephemeral())
settings = view.get_settings()
settings.set_allow_file_access_from_file_urls(False)
settings.set_enable_dns_prefetching(False)
settings.set_enable_html5_local_storage(False)
settings.set_enable_media(False)
settings.set_javascript_can_open_windows_automatically(False)
manager = view.get_user_content_manager()
for action, callback in (("save", save), ("close", close)):
    manager.connect("script-message-received::" + action, callback)
    manager.register_script_message_handler(action)
manager.add_script(WebKit2.UserScript.new(bundle, WebKit2.UserContentInjectedFrames.TOP_FRAME,
                                           WebKit2.UserScriptInjectionTime.END, None, None))


def decide(_, decision, kind):
    if kind == WebKit2.PolicyDecisionType.NEW_WINDOW_ACTION or (
            kind == WebKit2.PolicyDecisionType.NAVIGATION_ACTION
            and decision.get_navigation_action().get_request().get_uri() != "about:blank"):
        decision.ignore()
        return True
    return False


view.connect("decide-policy", decide)
view.connect("load-changed", loaded)
window.add(view)
window.show_all()
policy = "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'"
view.load_html(f'<!doctype html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" '
               f'content="{policy}"><body style="background:#101822"></body>', None)
Gtk.main()
db.close()
