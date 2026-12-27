# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"""Table of page-reader scores; `run.sh` starts it.

The test's own `evaluate.py` does the scoring, untouched. Before that, every
reader's Markdown links are reduced to their labels and its images are left
out, because the expected texts hold neither addresses nor pictures.
"""

import gzip
import json
import re
import subprocess
import sys
from pathlib import Path
from statistics import mean, median
from time import perf_counter

data, split, step, nab = Path(sys.argv[1]), sys.argv[2], int(sys.argv[3]), sys.argv[4]
sys.path.insert(0, str(data))
from evaluate import load_ground_truth, word_f1  # noqa: E402

ADDRESS = r"\((?:<[^>]*>|(?:[^()\s]|\([^()\s]*\))*)(?:\s+\"[^\"]*\")?\)"
LABEL = r"\[((?:[^\[\]]|\[[^\[\]]*\])*)\]"
IMAGE = re.compile("!" + LABEL + ADDRESS)
LINK = re.compile(LABEL + ADDRESS)


def without_addresses(markdown):
    return LINK.sub(r"\1", IMAGE.sub("", markdown))


def ask_nab(**env):
    sent = "\n".join(json.dumps(page) for page in pages)
    reply = subprocess.run([nab], input=sent, stdout=subprocess.PIPE, text=True, check=True, env=env)
    return [json.loads(line) for line in reply.stdout.strip("\n").split("\n")]


def ask_library(extract):
    replies = []
    for page in pages:
        began = perf_counter()
        text = extract(page["html"], page["url"])
        replies.append([text or "", (perf_counter() - began) * 1e3])
    return replies


def rs_trafilatura(html, url):
    from rs_trafilatura import extract

    return extract(html, url=url).main_content


def trafilatura(html, url):
    from trafilatura import extract

    return extract(html, url=url)


truth = load_ground_truth(split)
names = sorted(truth)[::step]
pages = []
for name in names:
    about = json.loads((data / split / "ground-truth" / f"{name}.json").read_text())
    html = gzip.decompress((data / split / "html" / f"{name}.html.gz").read_bytes())
    pages.append({"url": about.get("url") or None, "html": html.decode(errors="replace")})

kinds = sorted({truth[name]["page_type"] for name in names})
print(f"{'reader':<16}", *(f"{kind[:10]:>10}" for kind in ["all", *kinds]), "median ms", "slowest ms")
for reader, replies in {
    "nab": lambda: ask_nab(),
    "nab classic": lambda: ask_nab(NAB_PAGE_READER="classic"),
    "rs-trafilatura": lambda: ask_library(rs_trafilatura),
    "trafilatura": lambda: ask_library(trafilatura),
}.items():
    texts, times = zip(*replies())
    f1 = {
        name: word_f1(without_addresses(text), truth[name]["main_content"])[2]
        for name, text in zip(names, texts, strict=True)
    }
    (data / f"{split}-{reader}.json").write_text(json.dumps(f1, indent=0))
    by_kind = [[f1[n] for n in names if truth[n]["page_type"] == kind] for kind in kinds]
    cells = (f"{mean(scores):10.3f}" for scores in [list(f1.values()), *by_kind])
    print(f"{reader:<16}", *cells, f"{median(times):9.1f} {max(times):10.0f}", flush=True)
