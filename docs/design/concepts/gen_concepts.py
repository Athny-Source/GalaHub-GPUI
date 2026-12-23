"""Generate GalaHub redesign concept art via OpenRouter Image API.

Usage: python gen_concepts.py <model> <src_ref|-> <prompt.txt> <out.png> [aspect] [resolution]
Prints one JSON line: out, model, bytes, dims, cost, sec, dropped.
Key: %LOCALAPPDATA%/hermes/profiles/ledger/.env (sk-or-v1-...); never echoed.
"""
import base64, json, os, re, sys, time, urllib.error, urllib.request


def load_key():
    envp = os.path.join(os.environ.get("LOCALAPPDATA", ""), "hermes", "profiles", "ledger", ".env")
    txt = open(envp, encoding="utf-8", errors="ignore").read()
    return re.search(r"sk-or-v1-[A-Za-z0-9_-]+", txt).group(0)


BASE = "https://openrouter.ai/api/v1"
HEADERS = {
    "Authorization": "Bearer " + load_key(),
    "Content-Type": "application/json",
    "HTTP-Referer": "https://hermes.local",
    "X-Title": "GalaHub concepts",
}


def post(path, body, timeout=300):
    req = urllib.request.Request(BASE + path, data=json.dumps(body).encode(), headers=HEADERS)
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.loads(r.read())


def data_url(path):
    mime = "image/png" if path.lower().endswith(".png") else "image/jpeg"
    return f"data:{mime};base64," + base64.b64encode(open(path, "rb").read()).decode()


def main():
    model, src, prompt_file, out = sys.argv[1:5]
    aspect = sys.argv[5] if len(sys.argv) > 5 else "16:9"
    resolution = sys.argv[6] if len(sys.argv) > 6 else "2K"
    refs = [] if src in ("-", "null") else [x.strip() for x in src.split(";") if x.strip()]
    prompt = open(prompt_file, encoding="utf-8").read()
    drop, t0, blocked = [], time.time(), 0
    for _attempt in range(6):
        body = {
            "model": model,
            "prompt": prompt,
            "response_format": "b64_json",
            "aspect_ratio": aspect,
            "resolution": resolution,
        }
        if refs:
            body["input_references"] = [{"type": "image_url", "image_url": {"url": data_url(r)}} for r in refs]
        for k in drop:
            body.pop(k, None)
        try:
            data = post("/images", body)
            item = (data.get("data") or [{}])[0]
            if item.get("b64_json"):
                raw = base64.b64decode(item["b64_json"])
            elif item.get("url"):
                with urllib.request.urlopen(item["url"], timeout=180) as r:
                    raw = r.read()
            else:
                raise RuntimeError("no image in Image API response: " + json.dumps(data)[:300])
            open(out, "wb").write(raw)
            from PIL import Image
            print(json.dumps({"out": out, "model": model, "bytes": len(raw),
                              "dims": list(Image.open(out).size),
                              "cost": (data.get("usage") or {}).get("cost"),
                              "sec": round(time.time() - t0, 1), "dropped": drop}))
            return
        except urllib.error.HTTPError as e:
            msg = e.read().decode("utf-8", "ignore")[:400]
            m = re.search(r"does not support:\s*([a-z_]+)", msg)
            if m and m.group(1) not in drop:
                drop.append(m.group(1))
                continue
            print(f"HTTP {e.code}: {msg}", file=sys.stderr)
            if e.code == 400:
                blocked += 1
                if blocked >= 4:
                    sys.exit("HTTP 400 four times: " + out)
                time.sleep(4)
                continue
            time.sleep(12)
        except Exception as e:
            print(str(e)[:300], file=sys.stderr)
            time.sleep(8)
    sys.exit("generation failed: " + out)


if __name__ == "__main__":
    main()
