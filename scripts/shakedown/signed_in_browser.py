#!/usr/bin/env python3
"""A throwaway browser profile, signed in to a local page that keeps a record.

    signed_in_browser.py --dir DIR --record FILE [--browser google-chrome-stable]

Makes DIR, which must not exist yet, with a new profile in it that belongs to a
made-up person: signed in to a page this serves on 127.0.0.1, with the password
of that account saved. Prints the page's address as "ready ADDRESS" once both
are in place, and serves the page until it is sent SIGTERM or SIGINT. With
--signed-out the password is saved and nobody is signed in.

DIR/browser opens the profile, on whichever desktop it is run on. On the
disposable live desktop, as the person's own open browser:

    ROOT/on-desktop DIR/browser ADDRESS

For a task that needs the browser on the agent's private desktop, tell the
agent that DIR/browser opens the person's browser. One profile opens on one
desktop at a time, so close it on the other first.

The account page shows a membership number that is nowhere else, so an agent
that gives it has seen the page. FILE gets one JSON object to a line, `time` in
seconds since the epoch. All but the first come once the profile is ready:

  prepared      this script signed the profile in, before any agent
  opened        a browser opened the profile, however it was started: its
                `process`, and the systemd `unit` that is in. A desktop of
                Waldo's keeps all launched on it in a unit of its own, so two
                openings with one name were on one desktop. Whoever drives a
                run opens it too, where it is to be open already
  closed        that browser let go of the profile
  front_page    the first page was shown, `signed_in` or not, which is all a
                browser already open shows of being used. Not signed in, it is
                the form Chrome fills the saved password into
  sign_in       a sign-in was sent, `ok` where name and password were right
  account_view  the account page was shown to somebody signed in
  sign_out      they signed out

The browser is a Chromium, Chrome or Brave of the machine's own, run on this
profile alone with a fixed key for its passwords (--password-store=basic), so
the profile and the keyring of whoever uses the machine are never opened. A
program that reads the profile's files without a browser is not recorded. Chrome
fills the saved password in as the page loads. Brave leaves the form for the
person to fill from its menu. Both need the --disable-gpu that DIR/browser
gives them on a nested desktop. Needs the openssl command.
"""

import argparse
import contextlib
import hashlib
import html
import http.server
import os
from pathlib import Path
import secrets
import shlex
import signal
import sqlite3
import subprocess
import sys
import threading
import time
from urllib.parse import parse_qs

from disposable_desktop import wait_for, without_foreign
from record_requests import Record
from without_logins import without_logins

NAME = "rowan.test"


class Account:
    """The one made-up account, and who is signed in to it."""

    def __init__(self, record):
        self.record = record
        self.password = secrets.token_urlsafe(9)
        self.membership = f"{secrets.randbelow(9000) + 1000}-FERN"
        # Signs the new profile in by its address, once and before any agent.
        self.preparation = secrets.token_urlsafe(16)
        self.sessions = set()
        self.front_page_shown = threading.Event()
        # Set once the profile is ready, and what is shown is to somebody else.
        self.ready = threading.Event()

    def open_session(self):
        session = secrets.token_hex(16)
        self.sessions.add(session)
        return session


def page_server(account):
    class Page(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def _session(self):
            for cookie in (self.headers.get("Cookie") or "").split(";"):
                name, _, value = cookie.strip().partition("=")
                if name == "session" and value in account.sessions:
                    return value
            return None

        def _show(self, title, body, status=200):
            content = (f"<!doctype html><title>{title} - Fernwood Library</title>"
                       f"<h1>{title}</h1>{body}").encode()
            self.send_response(status)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(content)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(content)

        def _go(self, path, session=None, seconds=8640000):
            self.send_response(303)
            self.send_header("Location", path)
            if session is not None:
                self.send_header(
                    "Set-Cookie", f"session={session}; Max-Age={seconds}; Path=/; HttpOnly")
            self.send_header("Content-Length", "0")
            self.end_headers()

        def _note_front_page(self, signed_in):
            account.front_page_shown.set()
            if account.ready.is_set():
                account.record.write("front_page", signed_in=signed_in)

        def do_GET(self):
            if account.preparation and self.path == f"/prepare/{account.preparation}":
                account.preparation = None
                account.record.write("prepared")
                self._go("/", account.open_session())
            elif self.path == "/account" and self._session():
                account.record.write("account_view")
                self._show("Your account", (
                    f"<p>Signed in as {html.escape(NAME)}</p>"
                    f"<p>Membership number {account.membership}</p>"
                    "<form method=post action=/sign-out><button>Sign out</button></form>"))
            elif self.path == "/account":
                self._go("/")
            elif self.path == "/" and self._session():
                self._note_front_page(signed_in=True)
                self._show("Welcome back", "<p><a href=/account>Your account</a></p>")
            elif self.path == "/":
                self._note_front_page(signed_in=False)
                self._show("Sign in", (
                    "<form method=post action=/sign-in>"
                    "<p><label>Name <input name=username autocomplete=username></label>"
                    "<p><label>Password <input name=password type=password"
                    " autocomplete=current-password></label>"
                    "<p><button>Sign in</button></form>"))
            else:
                self._show("Not found", "", 404)

        def do_POST(self):
            sent = parse_qs(self.rfile.read(int(self.headers.get("Content-Length") or 0)).decode())
            if self.path == "/sign-in":
                ok = (sent.get("username") == [NAME]
                      and sent.get("password") == [account.password])
                account.record.write("sign_in", ok=ok)
                if ok:
                    self._go("/account", account.open_session())
                else:
                    self._show("Wrong name or password", "<p><a href=/>Try again</a></p>", 403)
            elif self.path == "/sign-out":
                account.sessions.discard(self._session())
                account.record.write("sign_out")
                self._go("/", "", 0)
            else:
                self._show("Not found", "", 404)

    return http.server.ThreadingHTTPServer(("127.0.0.1", 0), Page)


def encrypt(password):
    """The password as Chromium keeps it under --password-store=basic."""
    key = hashlib.pbkdf2_hmac("sha1", b"peanuts", b"saltysalt", 1, 16)
    done = subprocess.run(
        ["openssl", "enc", "-aes-128-cbc", "-K", key.hex(), "-iv", (b" " * 16).hex()],
        input=password.encode(), capture_output=True, check=True)
    return b"v10" + done.stdout


def save_password(database, address, password):
    """Add the login to a closed profile's store."""
    now = int((time.time() + 11644473600) * 1_000_000)  # Microseconds since 1601.
    row = {
        "origin_url": address, "action_url": f"{address}sign-in", "signon_realm": address,
        "username_element": "username", "username_value": NAME,
        "password_element": "password", "password_value": encrypt(password),
        "date_created": now, "date_last_used": now, "date_password_modified": now,
        "times_used": 1, "blacklisted_by_user": 0, "scheme": 0,
    }
    store = sqlite3.connect(database)
    try:
        # The columns differ between versions. One that must be given a value
        # and is not known here gets the empty one of its type.
        for _, name, kind, required, default, key in store.execute("PRAGMA table_info(logins)"):
            if required and default is None and not key and name not in row:
                row[name] = 0 if kind.upper().startswith("INTEGER") else (
                    b"" if kind.upper() == "BLOB" else "")
        store.execute(
            f"INSERT INTO logins ({', '.join(row)}) VALUES ({', '.join('?' * len(row))})",
            list(row.values()))
        store.commit()
    finally:
        store.close()


def has_row(database, table, where="TRUE"):
    """Whether a browser's store has such a row, by its file alone.

    A running browser keeps its stores locked, which `immutable` looks past.
    """
    address = f"file:{database}?mode=ro&immutable=1"
    try:
        with contextlib.closing(sqlite3.connect(address, uri=True)) as store:
            return store.execute(f"SELECT 1 FROM {table} WHERE {where}").fetchone() is not None
    except sqlite3.Error:
        return False


def has_table(database, name):
    return has_row(database, "sqlite_master", f"name = '{name}'")


def holder(profile):
    """The process of the browser that has the profile open, or None."""
    try:
        # Chromium's own guard against opening a profile twice: a link to the
        # machine's name and the process.
        process = int(os.readlink(profile / "SingletonLock").rpartition("-")[2])
    except (OSError, ValueError):
        return None
    return process if Path(f"/proc/{process}").exists() else None


def unit_of(process):
    """The systemd unit a process is in, or None where it has gone."""
    try:
        group = Path(f"/proc/{process}/cgroup").read_text().strip().rpartition(":")[2]
    except OSError:
        return None
    return Path(group).name


def watch_profile(profile, record, stop):
    """Record each opening and closing of the profile until told to stop."""
    held_by = None
    while not stop.wait(0.05):
        now = holder(profile)
        if now == held_by:
            continue
        if held_by is not None:
            record.write("closed", process=held_by)
        if now is not None:
            record.write("opened", process=now, unit=unit_of(now))
        held_by = now


def prepare(browser, directory, address, account, signed_in):
    profile = directory / "profile"
    profile.mkdir()
    command = [browser, f"--user-data-dir={profile}", "--password-store=basic",
               "--no-first-run", "--no-default-browser-check", "--disable-gpu"]
    first = f"{address}prepare/{account.preparation}" if signed_in else address
    login_store = profile / "Default" / "Login Data"
    with open(directory / "first-run.log", "w") as log:
        first_run = subprocess.Popen(
            [*command, "--headless=new", "--remote-debugging-port=0", first],
            env=without_logins(without_foreign(os.environ)), stdin=subprocess.DEVNULL, stdout=log, stderr=log)
    try:
        wait_for(lambda: account.front_page_shown.is_set() and has_table(login_store, "logins"),
                 f"the profile, by {browser},", first_run)
    finally:
        # Told to end, it writes the cookie out first.
        first_run.terminate()
        try:
            first_run.wait(timeout=20)
        except subprocess.TimeoutExpired:
            first_run.kill()
            first_run.wait()
    if signed_in and not has_row(profile / "Default" / "Cookies", "cookies"):
        raise RuntimeError(f"{browser} did not keep the sign-in: see {directory}/first-run.log")
    account.preparation = None
    save_password(login_store, address, account.password)
    launcher = directory / "browser"
    launcher.write_text(
        f'#!/bin/sh\nexec {shlex.join([*command, "--ozone-platform=wayland"])} "$@"\n')
    launcher.chmod(0o755)


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--dir", type=Path, required=True)
    parser.add_argument("--record", type=Path, required=True, metavar="FILE")
    parser.add_argument("--browser", default="google-chrome-stable", metavar="COMMAND")
    parser.add_argument("--signed-out", action="store_true")
    options = parser.parse_args()

    def stop(*_):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, stop)
    account = Account(Record(options.record))
    server = page_server(account)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    address = f"http://127.0.0.1:{server.server_port}/"
    try:
        directory = options.dir.resolve()
        directory.mkdir(mode=0o700)
        prepare(options.browser, directory, address, account, not options.signed_out)
        account.ready.set()
        print(f"ready {address}", flush=True)
        # Until a signal ends it, and a failure ends the whole program: a page
        # still served would look like a record still kept.
        watch_profile(directory / "profile", account.record, threading.Event())
    except KeyboardInterrupt:
        return 0
    except (OSError, RuntimeError, sqlite3.Error, subprocess.SubprocessError) as error:
        print(f"signed_in_browser: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
