# What runs on your machine

nab does its work on your own computer. The programs and models it uses run there too, and none of the jobs below needs an API key or an account.

| Job | Where it runs |
|-----------|---------------|
| Fetching a page | nab, which contacts the site you asked for |
| HTML, PDF and Office files to markdown | nab |
| Text in pictures (macOS) | Apple Vision framework |
| What a picture shows (macOS 27, Apple silicon) | the model built into macOS, with Apple Intelligence switched on |
| Speech to text | `fluidaudiocli` on the Apple Neural Engine; on other machines `sherpa-onnx` or `whisper`, in a build that includes them |
| Who speaks when | the same speech engine: FluidAudio or `sherpa-onnx` |
| Watching a URL for changes | nab |
| Talking to your assistant (MCP) | stdio, or HTTP on the address you give it |

`fluidaudiocli` is a separate program because its use of the Neural Engine needs Apple's Swift runtime. `nab models fetch fluidaudio` installs it, and nab starts it when there is something to transcribe.

## Exceptions

- **Your assistant sees the results.** When an assistant calls nab, the page or transcript goes to that assistant. If it uses an online model, the text goes there too.
- **Readers for some sites** (Twitter/X, LinkedIn, Instagram and others) ask a public interface for the post, such as FxTwitter or the site's own oEmbed address. If it is gone, nab reads the page itself.
- **`nab fetch --remote-fallback`** sends the page address to `r.jina.ai`. It is off unless you ask for it.
- **Active reading** in the MCP `analyze` tool asks the assistant that called nab. It is off unless you ask for it.
- **Daily heartbeat:** when it runs, a release build sends at most one a day to `https://telemetry.revaluator.ai/v1/heartbeat`; debug builds do not. `NAB_NO_TELEMETRY=1` switches it off.
- **Downloads:** nab fetches a model or a helper program when you install it, or the first time it is needed.

## Measured

On one Apple silicon MacBook that was busy with other work:

| Workload | Speed | Measured |
|----------|-----------|-----------|
| `nab analyze` on a 72-minute English audiobook | 75.5 s, 57 times faster than playing it | December 2026 |
| HTML to markdown, 10 KB page | 14.5 MB/s | April 2026 |
