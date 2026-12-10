# 本機模擬 Gemini API：把收到的第一張圖反色後回傳（同時支援 interactions 與 generateContent）
import base64, io, json, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from PIL import Image, ImageOps
CALLS = {"n": 0}
class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def _send(self, code, obj):
        b = json.dumps(obj).encode()
        self.send_response(code); self.send_header("Content-Type","application/json")
        self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def do_GET(self):
        if self.headers.get("x-goog-api-key") != "test-key": return self._send(403, {"error":{"message":"bad key"}})
        self._send(200, {"name":"models/x","displayName":"Mock Banana"})
    def do_POST(self):
        assert self.headers.get("x-goog-api-key") == "test-key"
        assert "key=" not in self.path
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        CALLS["n"] += 1
        if CALLS["n"] == 2:  # 第 2 次故意回 503 測試重試
            return self._send(503, {"error":{"message":"overloaded"}})
        if "interactions" in self.path:
            imgs = [x for x in body["input"] if x["type"] == "image"]
            data = imgs[0]["data"] if imgs else None
        else:
            parts = body["contents"][0]["parts"]
            data = next((p["inline_data"]["data"] for p in parts if "inline_data" in p), None)
        if data is None:
            im = Image.new("RGB", (64, 48), (0, 128, 255))
        else:
            im = ImageOps.invert(Image.open(io.BytesIO(base64.b64decode(data))).convert("RGB"))
        buf = io.BytesIO(); im.save(buf, "PNG"); b64 = base64.b64encode(buf.getvalue()).decode()
        if "interactions" in self.path:
            self._send(200, {"id":"i1","status":"completed","steps":[
                {"type":"thought","summary":[{"type":"image","data":"AAAA"}]},
                {"type":"model_output","content":[{"type":"text","text":"mock ok"},{"type":"image","data":b64}]}]})
        else:
            self._send(200, {"candidates":[{"content":{"parts":[{"text":"mock ok"},{"inlineData":{"mimeType":"image/png","data":b64}}]},"finishReason":"STOP"}]})
ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
