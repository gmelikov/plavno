"""Private, one-session yt-dlp resolver. Only the parent reads the protocol."""
import json
import sys
import yt_dlp

output = sys.stdout
sys.stdout = sys.stderr


def send(data):
    print(json.dumps(data, ensure_ascii=True), file=output, flush=True)


class Diagnostics:
    text = ""

    def debug(self, message):
        pass

    def warning(self, message):
        self.text = (self.text + str(message) + "\n")[:65536]

    error = warning


log = Diagnostics()
opts = yt_dlp.parse_options(sys.argv[1:]).ydl_opts
opts.update(logger=log, quiet=True, simulate=True)
fields = ("url", "ext", "acodec", "abr", "audio_channels", "protocol",
          "is_live", "available_at", "http_headers")
with yt_dlp.YoutubeDL(opts) as ydl:
    send({"ready": True})
    for line in sys.stdin:
        log.text = ""
        info = None
        try:
            result = ydl.extract_info("https://www.youtube.com/watch?v=" + line.strip(),
                                      download=False)
            ydl.save_cookies()
            info = {key: result.get(key) for key in fields}
        except Exception as exc:
            log.error(exc)
        send({"info": info, "errors": log.text})
