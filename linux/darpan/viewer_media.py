"""Low-latency GStreamer H.264 video decoder and Opus audio player for the Linux native viewer.

Key design choices (measured on GStreamer 1.24 + PyGObject):
* `appsrc is-live=true` + `avdec_h264 max-threads=2 thread-type=2` (slice threading) gives 0 buffered
  frames (no +16.7 ms frame-threading pipeline delay) and decodes both 4:2:0 and 4:4:4 High Predictive.
* `GLib.Bytes.new(bytes(mi.data))` copies out of `Gst.MapInfo` in ~2 ms at 1440p BGRx instead of the
  ~290 ms PyGObject buffer-protocol iteration trap (`GLib.Bytes.new(mi.data)`).
* Pipeline teardown (`set_state(Gst.State.NULL)`) ALWAYS executes OUTSIDE internal locks so it can
  never AB-BA deadlock with `appsink`'s `new-sample` streaming thread (`GST_PAD_STREAM_LOCK`), and
  generation counters drop any late samples from a superseded stream.
* Opus audio pipeline (`appsrc do-timestamp=true ! opusdec ! audioconvert ! audioresample ! autoaudiosink`)
  is created lazily on first packet and torn down automatically after silence (~2.5 s) or on
  mute/disconnect (0% idle overhead), with `pulsesink` low-latency tuning and `fakesink` fallback.
"""
import base64
import logging
import math
import os
import threading
import time
from dataclasses import dataclass

import gi

gi.require_version("Gst", "1.0")
from gi.repository import GLib, Gst  # noqa: E402

log = logging.getLogger("darpan.viewer_media")

_GST_INIT = False
_GST_LOCK = threading.Lock()
_AUDIO_SILENCE_TEARDOWN_S = 2.5


def ensure_gst():
    global _GST_INIT
    if not _GST_INIT:
        with _GST_LOCK:
            if not _GST_INIT:
                Gst.init(None)
                _GST_INIT = True


@dataclass
class DecodedFrame:
    width: int
    height: int
    stride: int
    pixel_format: str
    gbytes: object      # GLib.Bytes
    stream_id: int
    seq: int
    flags: int
    capture_us: int
    decode_ms: float


class VideoDecoder:
    """Zero-buffered-frame GStreamer H.264 Annex-B decoder with lock-free teardown & single-slot coalescing."""

    def __init__(self, on_frame=None, on_error=None, pixel_format="BGRx"):
        ensure_gst()
        self._on_frame = on_frame
        self._on_error = on_error
        self.pixel_format = pixel_format  # "BGRx" or "BGRA"
        self._pipe = None
        self._src = None
        self._sink = None
        self._lock = threading.Lock()
        self._slot_lock = threading.Lock()
        self._latest = None
        self._inflight = {}
        self._counter = 0
        self._gen = 0
        self._stream_id = None
        self._closed = False
        self.decoded_count = 0
        self.errors = []

    def _drain_bus_errors(self, pipe):
        if pipe is None:
            return
        bus = pipe.get_bus()
        if bus is None:
            return
        while True:
            msg = bus.pop_filtered(Gst.MessageType.ERROR)
            if msg is None:
                break
            err, dbg = msg.parse_error()
            text = "%s (%s)" % (err, dbg or "")
            self.errors.append(text)
            log.warning("video decoder error: %s", text)
            if self._on_error:
                try:
                    self._on_error(text)
                except Exception:
                    pass

    def _stop_pipeline(self, pipe):
        """Teardown GStreamer pipeline OUTSIDE self._lock to avoid AB-BA with GST_PAD_STREAM_LOCK."""
        if pipe is None:
            return
        self._drain_bus_errors(pipe)
        try:
            bus = pipe.get_bus()
            if bus is not None:
                bus.remove_signal_watch()
        except Exception:
            pass
        try:
            pipe.set_state(Gst.State.NULL)
        except Exception:
            pass

    def _detach_locked(self):
        pipe = self._pipe
        self._pipe = None
        self._src = None
        self._sink = None
        self._inflight.clear()
        self._counter = 0
        self._gen += 1
        with self._slot_lock:
            self._latest = None
        return pipe

    def _create_pipeline(self, gen):
        desc = (
            "appsrc name=src is-live=true format=time do-timestamp=false "
            "caps=video/x-h264,stream-format=byte-stream,alignment=au "
            "! avdec_h264 name=dec max-threads=2 thread-type=2 "
            "! videoconvert n-threads=2 "
            "! video/x-raw,format=%s "
            "! appsink name=sink sync=false drop=true max-buffers=1 "
            "emit-signals=true enable-last-sample=false" % self.pixel_format
        )
        pipe = Gst.parse_launch(desc)
        src = pipe.get_by_name("src")
        sink = pipe.get_by_name("sink")
        sink.connect("new-sample", self._on_new_sample, gen)
        bus = pipe.get_bus()
        bus.add_signal_watch()
        bus.connect("message::error", self._on_bus_error)
        ret = pipe.set_state(Gst.State.PLAYING)
        if ret == Gst.StateChangeReturn.FAILURE:
            self._stop_pipeline(pipe)
            raise RuntimeError("failed to start H.264 GStreamer decoder pipeline")
        return pipe, src, sink

    def reset(self, stream_id=None):
        """Reset decoder pipeline cleanly for a new stream id / resolution / chroma."""
        with self._lock:
            old_pipe = self._detach_locked()
            self._stream_id = stream_id
        self._stop_pipeline(old_pipe)

    def close(self):
        with self._lock:
            self._closed = True
            old_pipe = self._detach_locked()
        self._stop_pipeline(old_pipe)

    def take_latest(self):
        """Pop the single latest decoded frame for UI rendering, or None."""
        with self._slot_lock:
            frame = self._latest
            self._latest = None
            return frame

    def push(self, au_bytes, stream_id=0, seq=0, flags=0, capture_us=0):
        """Push one Annex-B H.264 access unit into the decoder."""
        old_pipe = None
        need_build = False
        build_gen = 0
        with self._lock:
            if self._closed:
                return False
            if self._pipe is None or (self._stream_id is not None and stream_id != self._stream_id):
                old_pipe = self._detach_locked()
                self._stream_id = stream_id
                build_gen = self._gen
                need_build = True
            else:
                src = self._src
                self._counter += 1
                pts = self._counter * 16_666_667
                self._inflight[pts] = (stream_id, seq, flags, capture_us, time.monotonic())
                if len(self._inflight) > 64:
                    self._inflight.pop(min(self._inflight), None)

        if old_pipe is not None:
            self._stop_pipeline(old_pipe)

        if need_build:
            new_pipe, new_src, new_sink = self._create_pipeline(build_gen)
            with self._lock:
                if self._closed or self._gen != build_gen:
                    # Another reset/close happened concurrently while starting the pipeline.
                    stale = new_pipe
                    src = None
                else:
                    stale = None
                    self._pipe = new_pipe
                    self._src = new_src
                    self._sink = new_sink
                    src = new_src
                    self._counter += 1
                    pts = self._counter * 16_666_667
                    self._inflight[pts] = (stream_id, seq, flags, capture_us, time.monotonic())
            if stale is not None:
                self._stop_pipeline(stale)
                return False

        buf = Gst.Buffer.new_wrapped(au_bytes)
        buf.pts = pts
        buf.dts = pts
        buf.duration = 16_666_667
        ret = src.emit("push-buffer", buf)
        return ret == Gst.FlowReturn.OK

    def _on_bus_error(self, _bus, msg):
        err, dbg = msg.parse_error()
        text = "%s (%s)" % (err, dbg or "")
        self.errors.append(text)
        log.warning("video decoder error: %s", text)
        if self._on_error:
            try:
                self._on_error(text)
            except Exception:
                pass

    def _on_new_sample(self, sink, gen):
        sample = sink.emit("pull-sample")
        if sample is None:
            return Gst.FlowReturn.OK
        # Fast-path drop if this pipeline generation has already been superseded.
        if gen != self._gen or self._closed:
            return Gst.FlowReturn.OK
        caps = sample.get_caps()
        st = caps.get_structure(0) if caps else None
        w = int(st.get_value("width")) if st else 0
        h = int(st.get_value("height")) if st else 0
        buf = sample.get_buffer()
        if buf is None or w <= 0 or h <= 0:
            return Gst.FlowReturn.OK
        ok, mi = buf.map(Gst.MapFlags.READ)
        if not ok:
            return Gst.FlowReturn.OK
        try:
            # CRITICAL: bytes(mi.data) avoids PyGObject's ~142x per-byte buffer copy penalty.
            raw = bytes(mi.data)
        finally:
            buf.unmap(mi)
        if len(raw) < w * h * 4 or (len(raw) % h) != 0:
            log.warning("unexpected decoded frame buffer size %d for %dx%d", len(raw), w, h)
            return Gst.FlowReturn.OK
        stride = len(raw) // h
        gbytes = GLib.Bytes.new(raw)

        pts = buf.pts
        with self._lock:
            if gen != self._gen or self._closed:
                return Gst.FlowReturn.OK
            meta = self._inflight.pop(pts, None)
            if meta is None:
                return Gst.FlowReturn.OK
            stream_id, seq, flags, capture_us, t0 = meta
            self.decoded_count += 1
        decode_ms = (time.monotonic() - t0) * 1000.0
        frame = DecodedFrame(w, h, stride, self.pixel_format, gbytes, stream_id, seq, flags, capture_us, decode_ms)
        with self._slot_lock:
            if gen != self._gen or self._closed:
                return Gst.FlowReturn.OK
            self._latest = frame
        if self._on_frame:
            try:
                self._on_frame(frame)
            except Exception:
                log.exception("on_frame callback failed")
        return Gst.FlowReturn.OK


class AudioPlayer:
    """Lazy GStreamer Opus audio player (0% idle CPU on silence, mute, or disconnect)."""

    def __init__(self, headless=False, on_pcm=None, silence_timeout_s=_AUDIO_SILENCE_TEARDOWN_S):
        ensure_gst()
        self.headless = bool(headless or os.environ.get("DARPAN_AUDIO_SINK") == "fakesink")
        self._on_pcm = on_pcm
        self._silence_timeout_s = float(silence_timeout_s)
        self._lock = threading.Lock()
        self._pipe = None
        self._src = None
        self._gen = 0
        self._enabled = True
        self._closed = False
        self._last_push = 0.0
        self._silence_timer = None
        self.packets_pushed = 0
        self.pcm_buffers = 0
        self.using_fakesink = False

    def _on_sink_child_added(self, _bin, child, _name):
        factory = child.get_factory()
        fname = factory.get_name() if factory else ""
        if fname == "pulsesink" or (child.find_property("buffer-time") and child.find_property("latency-time")):
            try:
                child.set_property("buffer-time", 40000)
                child.set_property("latency-time", 10000)
            except Exception:
                pass

    def _stop_pipeline(self, pipe):
        if pipe is None:
            return
        try:
            pipe.set_state(Gst.State.NULL)
        except Exception:
            pass

    def _detach_locked(self):
        pipe = self._pipe
        self._pipe = None
        self._src = None
        self._gen += 1
        timer = self._silence_timer
        self._silence_timer = None
        if timer is not None:
            timer.cancel()
        return pipe

    def _arm_silence_timer_locked(self, delay):
        if self._silence_timeout_s <= 0 or self._silence_timer is not None:
            return
        timer = threading.Timer(max(0.1, delay), self._on_silence_check)
        timer.daemon = True
        self._silence_timer = timer
        timer.start()

    def _on_silence_check(self):
        old_pipe = None
        with self._lock:
            self._silence_timer = None
            if self._pipe is None:
                return
            idle = time.monotonic() - self._last_push
            if idle >= self._silence_timeout_s - 0.05:
                old_pipe = self._detach_locked()
            else:
                self._arm_silence_timer_locked(self._silence_timeout_s - idle)
        self._stop_pipeline(old_pipe)

    def _create_pipeline(self, gen):
        if self._on_pcm is not None:
            sink_desc = "appsink name=sink sync=false emit-signals=true enable-last-sample=false"
            using_fakesink = True
        elif self.headless:
            sink_desc = "fakesink name=sink sync=false"
            using_fakesink = True
        else:
            sink_desc = "autoaudiosink name=sink"
            using_fakesink = False

        # do-timestamp=true timestamps live Opus buffers against the running clock so silence gaps
        # never get dropped as late on real sync=true PulseAudio/PipeWire sinks.
        base = (
            "appsrc name=src is-live=true format=time do-timestamp=true "
            "caps=audio/x-opus,rate=48000,channels=2,channel-mapping-family=0 "
            "! opusdec name=dec "
            "! audioconvert "
            "! audioresample "
            "! "
        )
        try:
            pipe = Gst.parse_launch(base + sink_desc)
        except GLib.Error as e:
            log.warning("audio pipeline launch failed (%s); falling back to fakesink", e)
            try:
                pipe = Gst.parse_launch(base + "fakesink name=sink sync=false")
                using_fakesink = True
            except GLib.Error:
                return None, None, True

        sink = pipe.get_by_name("sink")
        if self._on_pcm is not None:
            sink.connect("new-sample", self._on_new_pcm, gen)
        elif not using_fakesink:
            sink.connect("child-added", self._on_sink_child_added)
        ret = pipe.set_state(Gst.State.PLAYING)
        if ret == Gst.StateChangeReturn.FAILURE and not using_fakesink:
            self._stop_pipeline(pipe)
            try:
                pipe = Gst.parse_launch(base + "fakesink name=sink sync=false")
            except GLib.Error:
                return None, None, True
            using_fakesink = True
            ret = pipe.set_state(Gst.State.PLAYING)
        if ret == Gst.StateChangeReturn.FAILURE:
            self._stop_pipeline(pipe)
            return None, None, using_fakesink
        return pipe, pipe.get_by_name("src"), using_fakesink

    def _on_new_pcm(self, sink, gen):
        sample = sink.emit("pull-sample")
        if sample is None:
            return Gst.FlowReturn.OK
        if gen != self._gen or self._closed or not self._enabled:
            return Gst.FlowReturn.OK
        buf = sample.get_buffer()
        if buf is not None:
            self.pcm_buffers += 1
            if self._on_pcm:
                ok, mi = buf.map(Gst.MapFlags.READ)
                if ok:
                    try:
                        self._on_pcm(bytes(mi.data))
                    finally:
                        buf.unmap(mi)
        return Gst.FlowReturn.OK

    def set_enabled(self, enabled):
        old_pipe = None
        with self._lock:
            self._enabled = bool(enabled) and not self._closed
            if not self._enabled:
                old_pipe = self._detach_locked()
        self._stop_pipeline(old_pipe)

    def push(self, opus_bytes, first=False):
        old_pipe = None
        need_build = False
        build_gen = 0
        with self._lock:
            if self._closed or not self._enabled:
                return False
            if self._pipe is None:
                build_gen = self._gen
                need_build = True
                src = None
            else:
                src = self._src
                self._last_push = time.monotonic()
                self._arm_silence_timer_locked(self._silence_timeout_s)

        if need_build:
            new_pipe, new_src, using_fakesink = self._create_pipeline(build_gen)
            if new_pipe is None or new_src is None:
                return False
            with self._lock:
                if self._closed or not self._enabled or self._gen != build_gen or self._pipe is not None:
                    old_pipe = new_pipe
                    src = None
                else:
                    self._pipe = new_pipe
                    self._src = new_src
                    self.using_fakesink = using_fakesink
                    self._last_push = time.monotonic()
                    self._arm_silence_timer_locked(self._silence_timeout_s)
                    src = new_src
            if old_pipe is not None:
                self._stop_pipeline(old_pipe)
                return False

        buf = Gst.Buffer.new_wrapped(opus_bytes)
        buf.duration = 10_000_000  # 10 ms at 48 kHz
        ret = src.emit("push-buffer", buf)
        if ret == Gst.FlowReturn.OK:
            self.packets_pushed += 1
            return True
        return False

    def stop(self):
        """Teardown pipeline cleanly (can resume lazily if still enabled)."""
        with self._lock:
            old_pipe = self._detach_locked()
        self._stop_pipeline(old_pipe)

    def close(self):
        """Permanently disable and teardown pipeline (no further push can resurrect it)."""
        with self._lock:
            self._closed = True
            self._enabled = False
            old_pipe = self._detach_locked()
        self._stop_pipeline(old_pipe)


# ---------------------------------------------------------------- Self-test helpers

def split_annexb_access_units(data):
    """Split an Annex-B H.264 bitstream into individual access units (one picture per entry)."""
    nals = []
    n = len(data)
    i = 0
    start = -1
    while i + 2 < n:
        c = data[i + 2]
        if c > 1:
            i += 3
            continue
        if c == 1 and data[i] == 0 and data[i + 1] == 0:
            if start >= 0:
                end = i
                while end > start and data[end - 1] == 0:
                    end -= 1
                if end > start:
                    nals.append(data[start:end])
            i += 3
            start = i
        else:
            i += 1
    if 0 <= start < n:
        nals.append(data[start:n])

    aus = []
    cur = bytearray()
    for nal in nals:
        cur.extend(b"\x00\x00\x00\x01")
        cur.extend(nal)
        if (nal[0] & 0x1F) in (1, 5):
            aus.append(bytes(cur))
            cur = bytearray()
    return aus


def _load_png_rgb(path):
    """Decode an 8-bit RGB/RGBA PNG without Pillow using GdkPixbuf."""
    gi.require_version("GdkPixbuf", "2.0")
    from gi.repository import GdkPixbuf
    pb = GdkPixbuf.Pixbuf.new_from_file(path)
    return pb.get_width(), pb.get_height(), pb.get_n_channels(), pb.get_rowstride(), pb.get_pixels()


def psnr_bgrx_vs_png(frame, ref_png_path):
    """Compute RGB and luma PSNR between a decoded BGRx frame (top-left crop if larger) and ref PNG."""
    rw, rh, nch, rstride, ref_bytes = _load_png_rgb(ref_png_path)
    dec_bytes = frame.gbytes.get_data()
    if frame.width < rw or frame.height < rh:
        raise ValueError("decoded %dx%d smaller than reference %dx%d" % (frame.width, frame.height, rw, rh))

    sq_rgb = 0
    sq_y = 0
    count = rw * rh
    for y in range(rh):
        d_off = y * frame.stride
        r_off = y * rstride
        d_row = dec_bytes[d_off : d_off + rw * 4]
        r_row = ref_bytes[r_off : r_off + rw * nch]
        for x in range(rw):
            di = x * 4
            ri = x * nch
            db, dg, dr = d_row[di], d_row[di + 1], d_row[di + 2]
            rr, rg, rb = r_row[ri], r_row[ri + 1], r_row[ri + 2]
            dr_d = dr - rr
            dg_d = dg - rg
            db_d = db - rb
            sq_rgb += dr_d * dr_d + dg_d * dg_d + db_d * db_d
            dy = (2126 * dr_d + 7152 * dg_d + 722 * db_d) / 10000.0
            sq_y += dy * dy

    mse_rgb = sq_rgb / (count * 3.0)
    mse_y = sq_y / float(count)
    psnr_rgb = 99.0 if mse_rgb == 0 else 10.0 * math.log10((255.0 * 255.0) / mse_rgb)
    psnr_y = 99.0 if mse_y == 0 else 10.0 * math.log10((255.0 * 255.0) / mse_y)
    return psnr_rgb, psnr_y


# Real 10 ms, 48 kHz, stereo CELT Opus packets (400 Hz tone) for offline audio pipeline verification.
_OPUS_SMOKE_PACKETS = [
    base64.b64decode(p)
    for p in (
        "9KsD9nZ/rYYY71SGHjRuPAsLXt+LvFi0NZKjhKaM8y6fDesLAp0jqTNDppKESsRfIRjId/2mKpIWeZ+Z/4G5",
        "9La+Jdq6P+UNSloNhUnlczhmfLfy8R1SLvc+ftT2KB6ZYLhX0YL7N1iBr+Y68JIk4NmM8Yxx6sLYfcLTa0HdiQK/TNmbfTVNIkS8P17gZNx+6WHfhO0H+B4H5ipSSEURmf+5",
        "9LrWE9R+d3qsNMdS+tHfhcYwUs1kyoLUK19LiJzdgMs3o/El4hsKzwHS5PjZvlqt7lugIBCMUPyvqx1gDfLn5rgFfpmzxelU0iRLw/XvNcPrulh34f9B/nnnmdJNyCPcRAG5",
    )
]


def run_self_test(fixtures_dir=None, verbose=True):
    """Run real GStreamer H.264 decode + 0-buffer check + PSNR + Opus smoke test."""
    from . import config
    fdir = fixtures_dir or os.path.join(config.ROOT, "tools", "fixtures")
    fixtures = [
        ("vulkan-640x360.h264", "vulkan-640x360-last.png", 159, 640, 360),
        ("nonref-thin-line-640x360.h264", "nonref-thin-line-640x360-last.png", 139, 640, 360),
        ("vulkan-444-2560x1440.h264", "vulkan-444-2560x1440-last.png", 6, 2560, 1440),
    ]
    all_ok = True
    results = {}

    for h264_name, png_name, expect_frames, expect_w, expect_h in fixtures:
        h264_path = os.path.join(fdir, h264_name)
        png_path = os.path.join(fdir, png_name)
        if not os.path.isfile(h264_path):
            raise FileNotFoundError("fixture not found: %s" % h264_path)
        aus = split_annexb_access_units(open(h264_path, "rb").read())
        got_ev = threading.Event()
        frames = []

        def on_frame(fr):
            frames.append(fr)
            got_ev.set()

        dec = VideoDecoder(on_frame=on_frame)
        buffered = 0
        try:
            for idx, au in enumerate(aus):
                got_ev.clear()
                dec.push(au, stream_id=1, seq=idx)
                if not got_ev.wait(2.0):
                    buffered += 1
            last = frames[-1] if frames else None
            psnr_rgb, psnr_y = psnr_bgrx_vs_png(last, png_path) if last else (0.0, 0.0)
            ok = (
                len(aus) == expect_frames
                and len(frames) == expect_frames
                and buffered == 0
                and not dec.errors
                and last is not None
                and last.width == expect_w
                and last.height == expect_h
                and psnr_y > 35.0
                and psnr_rgb > 35.0
            )
            results[h264_name] = {
                "ok": ok,
                "frames": len(frames),
                "expected": expect_frames,
                "buffered": buffered,
                "size": (last.width, last.height) if last else (0, 0),
                "psnr_rgb": round(psnr_rgb, 2),
                "psnr_y": round(psnr_y, 2),
                "errors": list(dec.errors),
            }
            all_ok &= ok
            if verbose:
                print("  %s %-34s %d/%d frames, buffered=%d, %dx%d, PSNR=%.1f dB (Y=%.1f dB)" % (
                    "PASS" if ok else "FAIL", h264_name, len(frames), expect_frames, buffered,
                    last.width if last else 0, last.height if last else 0, psnr_rgb, psnr_y,
                ))
        finally:
            dec.close()

    # Opus audio decode smoke check
    pcm_chunks = []
    pcm_ev = threading.Event()

    def on_pcm(data):
        pcm_chunks.append(len(data))
        if len(pcm_chunks) >= len(_OPUS_SMOKE_PACKETS):
            pcm_ev.set()

    player = AudioPlayer(headless=True, on_pcm=on_pcm)
    try:
        for i, pkt in enumerate(_OPUS_SMOKE_PACKETS):
            player.push(pkt, first=(i == 0))
        pcm_ev.wait(2.0)
        opus_ok = len(pcm_chunks) >= len(_OPUS_SMOKE_PACKETS) and sum(pcm_chunks) > 0
        results["opus_smoke"] = {"ok": opus_ok, "buffers": len(pcm_chunks), "bytes": sum(pcm_chunks)}
        all_ok &= opus_ok
        if verbose:
            print("  %s %-34s %d PCM buffers (%d bytes)" % (
                "PASS" if opus_ok else "FAIL", "opus-48khz-stereo-10ms", len(pcm_chunks), sum(pcm_chunks),
            ))
    finally:
        player.close()

    return all_ok, results
