"""Touchpad gesture global and routing session check for headless backend."""

import __main__ as session
import socket
import struct
import subprocess


def _bind_gestures(sock_path):
    """Verify live server binds zwp_pointer_gestures_v1 v3 and all three gesture handles."""
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(5)
    buf = bytearray()
    next_id = 2

    def alloc():
        nonlocal next_id
        oid = next_id
        next_id += 1
        return oid

    def send(oid, opcode, payload=b""):
        sock.sendall(struct.pack("=II", oid, ((len(payload) + 8) << 16) | opcode) + payload)

    def sync(on_event=None):
        cb = alloc()
        send(1, 0, struct.pack("=I", cb))
        while True:
            while len(buf) >= 8:
                oid, header = struct.unpack_from("=II", buf, 0)
                size, op = header >> 16, header & 0xFFFF
                if len(buf) < size:
                    break
                body = bytes(buf[8:size])
                del buf[:size]
                if oid == 1 and op == 0:
                    raise RuntimeError(f"wl_display error: {body!r}")
                if on_event is not None:
                    on_event(oid, op, body)
                if oid == cb and op == 0:
                    return
            chunk = sock.recv(4096)
            session.require(bool(chunk), "server closed connection unexpectedly")
            buf.extend(chunk)

    sock.connect(str(sock_path))
    try:
        reg = alloc()
        send(1, 1, struct.pack("=I", reg))
        globals_map = {}

        def on_event(oid, op, body):
            if oid == reg and op == 0:
                name, size = struct.unpack_from("=II", body, 0)
                iface = body[8 : 8 + size - 1].decode()
                ver = struct.unpack_from("=I", body, 8 + ((size + 3) & ~3))[0]
                globals_map[iface] = (name, ver)

        sync(on_event)
        for iface, expected in (("wl_seat", 5), ("zwp_pointer_gestures_v1", 3)):
            session.require(iface in globals_map, f"missing global {iface}")
            _, ver = globals_map[iface]
            session.require(ver >= expected, f"{iface} version {ver} < {expected}")
        seat_name, _ = globals_map["wl_seat"]
        mgr_name, _ = globals_map["zwp_pointer_gestures_v1"]
        seat, mgr, ptr = alloc(), alloc(), alloc()
        send(reg, 0, struct.pack("=I", seat_name) + session.wl_string("wl_seat") + struct.pack("=II", 5, seat))
        send(reg, 0, struct.pack("=I", mgr_name) + session.wl_string("zwp_pointer_gestures_v1") + struct.pack("=II", 3, mgr))
        send(seat, 0, struct.pack("=I", ptr))
        handles = []
        for op in (0, 1, 3):  # get_swipe_gesture, get_pinch_gesture, get_hold_gesture
            h = alloc()
            send(mgr, op, struct.pack("=II", h, ptr))
            handles.append(h)
        sync()
        for h in handles:
            send(h, 0)  # destroy
        send(mgr, 2)  # release
        sync()
    finally:
        sock.close()


def headless_gestures(directory, binary):
    cache, env = session.private_env(directory)
    with session.server(env, binary) as (name, _, _):
        text = session.inspect(env, name)
        versions = {iface: int(ver) for iface, ver in session.INTERFACE_RE.findall(text)}
        session.require(
            versions.get("zwp_pointer_gestures_v1") == 3,
            f"expected zwp_pointer_gestures_v1 v3, got {versions.get('zwp_pointer_gestures_v1')!r}",
        )
        _bind_gestures(directory / name)
    subprocess.run(
        ["cargo", "test", "--locked", "-p", "qtile-wayland", "input::gesture::tests"],
        cwd=session.ROOT,
        check=True,
    )
    session.require(list(directory.iterdir()) == [cache], "unexpected runtime files")
    print(
        "Headless gestures passed (zwp_pointer_gestures_v1 v3 bound; "
        "input::gesture::tests ok; GAP: physical laptop touchpad 3-/4-finger check)"
    )


CASES = {
    ("headless", "gestures"): headless_gestures,
}
