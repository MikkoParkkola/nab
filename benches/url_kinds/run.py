#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"""Fetch three public URLs of every kind with nab and check what comes back.

Usage: python3 benches/url_kinds/run.py [--nab PATH] [kind ...]

Prints the Markdown table stored in results/. For each URL:
  Content   every expected phrase is in the text nab gives
  Shape     the text has the structure of its kind (headings, table, code, list)
  Tokens    characters / 4
  Hosts     the hosts nab asked a local proxy for, which it is told to use for
            every request; "none seen" means the proxy was not used.
            A host that is not the page's own is something the fetch sent elsewhere. Audio and video are fetched without the
            proxy, because nab transcribes nothing behind one, so their hosts
            are not seen
Standard library only. The outputs are saved in out/, which is not committed.
"""
import argparse
import os
import re
import select
import socket
import subprocess
import threading
import time
from pathlib import Path

HEADING, TABLE, CODE, LIST, LINK = r"^#{1,6} ", r"^\|.*\|", "```", r"^\s*(?:[-*]|\d+\.) ", r"\]\("
WIKI = "https://upload.wikimedia.org/wikipedia/commons"
RAW = "https://raw.githubusercontent.com"
SPEECH = "https://www.voiptroubleshooter.com/open_speech/american"

# kind -> (shape its text must have, [(url, phrases only the main content holds)])
CORPUS = {
    "article": (HEADING, [
        ("https://en.wikipedia.org/wiki/Alan_Turing", ["Bletchley Park"]),
        ("https://blog.rust-lang.org/2015/05/15/Rust-1.0/", ["Rust 1.0", "stability"]),
        ("https://www.nasa.gov/history/apollo-11-mission-overview/", ["Armstrong", "Eagle"])]),
    "documentation": (CODE, [
        ("https://docs.python.org/3/library/json.html", ["json.dumps", "JSONDecodeError"]),
        ("https://doc.rust-lang.org/book/ch04-01-what-is-ownership.html", ["String::from", "borrow"]),
        ("https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Status/418", ["teapot"])]),
    "JavaScript page": (LIST + "|" + TABLE + "|" + HEADING, [
        ("https://quotes.toscrape.com/js/", ["Albert Einstein"]),
        ("https://quotes.toscrape.com/js-delayed/", ["Albert Einstein"]),
        ("https://quotes.toscrape.com/scroll", ["Albert Einstein"])]),
    "list over pages": (LINK, [
        ("https://quotes.toscrape.com/", ["Albert Einstein", "whetstone"]),
        ("https://books.toscrape.com/", ["Tipping the Velvet", "In Her Wake"]),
        ("https://www.scrapethissite.com/pages/forms/", ["Boston Bruins", "Tampa Bay Lightning"])]),
    "table": (TABLE, [
        ("https://www.w3schools.com/html/html_tables.asp", ["|Alfreds Futterkiste|Maria Anders|"]),
        ("https://en.wikipedia.org/wiki/List_of_highest_mountains_on_Earth", ["Kangchenjunga"]),
        ("https://www.iana.org/assignments/http-status-codes/http-status-codes.xhtml", ["Misdirected Request"])]),
    "PDF": (HEADING + "|" + TABLE, [
        ("https://arxiv.org/pdf/1706.03762", ["Attention Is All You Need", "Multi-Head Attention"]),
        ("https://www.w3.org/WAI/ER/tests/xhtml/testfiles/resources/pdf/dummy.pdf", ["Dummy PDF file"]),
        ("https://www.irs.gov/pub/irs-pdf/fw9.pdf", ["Taxpayer Identification Number"])]),
    "office document": (HEADING + "|" + TABLE, [
        ("https://calibre-ebook.com/downloads/demos/demo.docx", ["Demonstration of DOCX"]),
        (RAW + "/apache/poi/trunk/test-data/spreadsheet/SampleSS.xlsx", ["2nd row 2nd column"]),
        (RAW + "/apache/poi/trunk/test-data/slideshow/SampleShow.pptx", ["This is the second slide", "notes of the first slide"])]),
    "feed": (LIST + "|" + HEADING, [
        ("https://github.com/python/cpython/releases.atom", ["v3."]),
        ("https://feeds.bbci.co.uk/news/rss.xml", ["BBC News"]),
        ("https://blog.rust-lang.org/feed.xml", ["Announcing Rust"])]),
    "JSON": (r"[\[{]", [
        ("https://api.github.com/repos/rust-lang/rust", ["full_name"]),
        ("https://jsonplaceholder.typicode.com/users", ["Leanne Graham"]),
        ("https://pypi.org/pypi/requests/2.32.0/json", ["Python HTTP for Humans"])]),
    "plain text": (r"\S", [
        ("https://www.rfc-editor.org/rfc/rfc2324.txt", ["Hyper Text Coffee Pot"]),
        ("https://www.gutenberg.org/files/11/11-0.txt", ["Rabbit-Hole"]),
        (RAW + "/torvalds/linux/master/COPYING", ["GPL-2.0"])]),
    "source code": (r"\n[ \t]+\S|" + CODE, [
        ("https://github.com/python/cpython/blob/main/Lib/this.py", ["Gur Mra bs Clguba"]),
        ("https://github.com/rust-lang/rust/blob/main/library/core/src/option.rs", ["pub enum Option"]),
        (RAW + "/torvalds/linux/master/kernel/pid.c", ["alloc_pid"])]),
    "photo": (r"\w{3}", [
        (WIKI + "/3/3a/Cat03.jpg", ["cat"]),
        ("https://www.gstatic.com/webp/gallery/1.jpg", ["mountain"]),
        ("https://www.gstatic.com/webp/gallery/4.jpg", ["tree"])]),
    "picture with text": (r"\w{3}", [
        ("https://tesseract.projectnaptha.com/img/eng_bw.png", ["Mild Splendour"]),
        (RAW + "/tesseract-ocr/test/main/testing/phototest.tif", ["quick brown dog"]),
        (RAW + "/tesseract-ocr/test/main/testing/eurotext.tif", ["brown"])]),
    "audio file": (r"\w{3}", [
        (SPEECH + "/OSR_us_000_0010_8k.wav", ["canoe"]),
        (SPEECH + "/OSR_us_000_0011_8k.wav", ["sun rose"]),
        ("https://archive.org/download/testmp3testfile/mpthreetest.mp3", ["test"])]),
    "podcast page": (HEADING, [
        ("https://changelog.com/podcast/600", ["Changelog"]),
        ("https://www.thisamericanlife.org/1/new-beginnings", ["New Beginnings"]),
        ("https://99percentinvisible.org/episode/99-invisible-01-99-noise/", ["noise"])]),
    "video file": (r"\w{3}", [
        ("https://media.w3.org/2010/05/sintel/trailer.mp4", ["gatekeepers"]),
        ("https://media.w3.org/2010/05/bunny/trailer.mp4", ["rabbit"]),
        ("https://interactive-examples.mdn.mozilla.net/media/cc0-videos/flower.mp4", ["flower"])]),
    "video site": (r"\w{3}", [
        ("https://www.youtube.com/watch?v=jNQXAC9IVRw", ["elephants"]),
        ("https://www.youtube.com/watch?v=UF8uR6Z6KLc", ["Stanford", "calligraphy"]),
        ("https://vimeo.com/22439234", ["Teide"])]),
}

MEDIA = {"audio file", "video file", "video site"}


class Proxy:
    """A local HTTP proxy that notes the hosts it is asked to connect to."""

    def __init__(self):
        self.hosts = set()
        self.server = socket.create_server(("127.0.0.1", 0))
        self.url = f"http://127.0.0.1:{self.server.getsockname()[1]}"
        threading.Thread(target=self.accept, daemon=True).start()

    def accept(self):
        while True:
            client, _ = self.server.accept()
            threading.Thread(target=self.tunnel, args=(client,), daemon=True).start()

    def tunnel(self, client):
        with client:
            head = b""
            while b"\r\n\r\n" not in head:
                part = client.recv(65536)
                if not part:
                    return
                head += part
            method, target = head.split(b" ", 2)[:2]
            if method != b"CONNECT":  # every URL in the list is https
                client.sendall(b"HTTP/1.1 501 Not Implemented\r\nContent-Length: 0\r\n\r\n")
                self.hosts.add("plain http: " + target.decode("latin-1")[:80])
                return
            host, _, port = target.decode("latin-1").rpartition(":")
            self.hosts.add(host)
            try:
                remote = socket.create_connection((host.strip("[]"), int(port)), 20)
            except OSError:
                client.sendall(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                return
            with remote:
                remote.settimeout(None)
                client.sendall(b"HTTP/1.1 200 OK\r\n\r\n")
                pair = {client: remote, remote: client}
                try:
                    while True:
                        for end in select.select(list(pair), [], [])[0]:
                            data = end.recv(65536)
                            if not data:
                                return
                            pair[end].sendall(data)
                except OSError:
                    return


def check(url, text, shape, phrases):
    """Return (missing phrases, has the shape) for nab's text after its header."""
    # The header repeats the URL and ends with the size line "📄 Body: N bytes": only what follows
    # counts. A site reader's text has no header.
    header, marker, rest = text.partition("📄 Body")
    body = rest.partition("\n")[2] if marker else header
    # A file name in the text ("Cat03.jpg") does not say what the picture shows.
    body = body.replace(url, "").replace(url.rpartition("/")[2] or url, "")
    missing = [p for p in phrases if p.lower() not in body.lower()]
    # Feed markup and raw bytes are not text for a reader.
    missing += [f"has {bad!r}" for bad in ("<entry>", "<item>", "\0") if bad in body]
    return missing, bool(re.search(shape, body, re.M))


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--nab", default="nab")
    parser.add_argument("kind", nargs="*", choices=[[], *CORPUS], default=[])
    args = parser.parse_args()
    out = Path(__file__).parent / "out"
    out.mkdir(exist_ok=True)
    proxy = Proxy()
    print("| Kind | URL | Content | Shape | Tokens | Seconds | Hosts |\n|---|---|---|---|---|---|---|", flush=True)
    for kind in args.kind or CORPUS:
        shape, rows = CORPUS[kind]
        env = dict(os.environ)
        if kind not in MEDIA:
            env.update(HTTPS_PROXY=proxy.url, HTTP_PROXY=proxy.url, ALL_PROXY=proxy.url)
        for number, (url, phrases) in enumerate(rows, 1):
            proxy.hosts = set()
            start = time.monotonic()
            try:
                run = subprocess.run([args.nab, "fetch", "--cookies", "none", "--no-save", url], env=env,
                                     stdin=subprocess.DEVNULL, capture_output=True, timeout=300)
                text = run.stdout.decode("utf-8", "replace")
                errors = run.stderr.decode("utf-8", "replace")
            except subprocess.TimeoutExpired:
                run, text, errors = subprocess.CompletedProcess([], 124), "", "no answer in 300 s"
            seconds = time.monotonic() - start
            name = f"{kind.replace(' ', '-')}-{number}"
            (out / f"{name}.md").write_text(text)
            (out / f"{name}.err").write_text(errors)
            missing, shaped = check(url, text, shape, phrases)
            if run.returncode:
                missing.append(f"exit code {run.returncode}")
            content = "yes" if not missing else "no: " + ", ".join(missing).replace("|", "\\|")
            print(f"| {kind} | {url} | {content} | {'yes' if shaped else 'no'} | {len(text) // 4} | {seconds:.1f} | "
                  f"{'not seen' if kind in MEDIA else ', '.join(sorted(proxy.hosts)) or 'none seen'} |", flush=True)


if __name__ == "__main__":
    main()
