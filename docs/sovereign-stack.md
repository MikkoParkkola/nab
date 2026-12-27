# What runs on your machine

nab does its work on your own computer. The programs and models it uses run there too, and none of the jobs below needs an API key or an account.

| Job | Where it runs |
|-----------|---------------|
| Fetching a page | nab, which contacts the site you asked for |
| HTML, PDF and Office files to markdown | nab |
| Text in pictures (macOS) | Apple Vision framework |
| What a picture shows (macOS 27, Apple silicon) | the model built into macOS |
| Speech to text | `fluidaudiocli` on the Apple Neural Engine; `sherpa-onnx` or `whisper` on other machines |
| Who speaks when | FluidAudio |
| Watching a URL for changes | nab |
| Talking to your assistant (MCP) | stdio, or HTTP on localhost |

`fluidaudiocli` is a separate program because Apple's Neural Engine needs the Swift runtime. `nab models fetch fluidaudio` installs it, and nab starts it when there is something to transcribe.

## Exceptions

- **Readers for some sites** (Twitter/X, LinkedIn, Instagram and others) ask a public interface for the post, such as FxTwitter or the site's own oEmbed address. If it is gone, nab reads the page itself.
- **`nab fetch --remote-fallback`** sends the page address to `r.jina.ai`. It is off unless you ask for it.
- **Active reading** in the MCP `analyze` tool asks the assistant that called nab. That assistant may use an online model. It is off unless you ask for it.
- **Daily heartbeat:** a release build sends one a day to `https://telemetry.revaluator.ai/v1/heartbeat`; debug builds do not. `NAB_NO_TELEMETRY=1` switches it off.
- **Downloads:** nab fetches a model or a helper program when you install it.

## Measured

On an Apple silicon MacBook that was busy with other work:

| Workload | Speed |
|----------|-----------|
| `nab analyze` on a 72-minute English audiobook | 75.5 s, 57 times faster than playing it |
| HTML to markdown, 10 KB page | 14.5 MB/s |
