# Vision

nab is a universal web fetcher for any internet content that has a URL. Give it a URL and it gives back the content as structured text that an LLM can easily understand, in few tokens and fast.

- **Any URL.** Web pages, documents, feeds, data, source code, pictures, audio and video.
- **Structured text.** Headings, lists, tables, links and code keep their shape. Menus and other clutter are left out.
- **Few tokens, fast.** The answer holds what a reader needs, and nothing is lost without a word about it.
- **Local.** nab runs on your machine and does not depend on third-party services. The tools and models it uses run on your machine too.
- **Multimodal.** nab reads the text in pictures, says what pictures and videos show, and writes down what is said in audio and video.

## How far nab is

`benches/url_kinds/run.py` fetches three public URLs of every kind and checks the content, its structure, the tokens and the seconds. For everything but audio and video it also lists the hosts nab contacted, as seen by a local proxy. The results of each measured version are in [benches/url_kinds/results](../benches/url_kinds/results).
