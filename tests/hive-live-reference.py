"""Read-only original page renderer using the active Hive data adapter."""
import importlib.util
import os
import re
import sys
from http.server import ThreadingHTTPServer

sys.path.insert(0, os.environ["CI_FRONTEND"])
import backend
import ui

spec = importlib.util.spec_from_file_location("original", os.environ["CI_REFERENCE"])
original = importlib.util.module_from_spec(spec)
spec.loader.exec_module(original)
original.nixbot = backend.frontend_api
original.load = backend.load
original.secret_value = ui.secret_value
original.nixbot_state = ui.muros_state
original_layout = original.layout
original_post_button = original.post_button


def post_button(action, label, *args, **kwargs):
    result = original_post_button(action, label, *args, **kwargs)
    if action.endswith("/toggle") and label == "Disable":
        result = original_post_button(action.removesuffix("/toggle") + "/trigger", "Build now", "small") + result
    return result


original.post_button = post_button


def layout(*args, **kwargs):
    result = original_layout(*args, **kwargs).replace("nixbot", "Muros")
    title, body, user = args[:3]
    if user and re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", title):
        repo = backend.api("GET", "/api/v1/repos/" + title)
        controls = ""
        if repo["enabled"]:
            action = "/-/repo/pull_based/" + title + "/trigger"
            controls = original_post_button(action, "Build now", "small")
        controls += '<a class="btn ghost small" href="/-/repo/pull_based/' + title + '/settings">Rules</a>'
        result = result.replace("</h1></div><section class=set><h3>builds", "</h1>" + controls + "</div><section class=set><h3>builds")
    return result


original.layout = layout


class ReadOnly(original.Handler):
    def do_POST(self):
        self.reply(405, "read-only reference")


ThreadingHTTPServer(("127.0.0.1", 8092), ReadOnly).serve_forever()
