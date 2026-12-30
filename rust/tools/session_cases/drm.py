"""DRM session checks that run without physical seat hardware."""

import __main__ as session
import subprocess


def headless_no_seat(directory, binary):
    cache, env = session.private_env(directory)
    for key in ("XDG_SESSION_ID", "SEATD_SOCK", "LIBSEAT_BACKEND"):
        env.pop(key, None)
    # Force an unavailable backend so logind/seatd login sessions cannot accidentally grant a seat.
    env["LIBSEAT_BACKEND"] = "none"
    result = subprocess.run(
        [binary, "start", "--backend", "drm", "--config", "fixtures/slice.toml"],
        cwd=session.ROOT,
        env=env,
        capture_output=True,
        text=True,
        timeout=5,
        check=False,
    )
    session.require(result.returncode != 0, f"expected nonzero exit, got {result.returncode}")
    session.require(result.stdout == "", f"unexpected stdout: {result.stdout!r}")
    stderr = result.stderr
    session.require("panicked" not in stderr.lower(), f"unexpected panic:\n{stderr}")
    session.require(
        "libseat" in stderr.lower() or "drm backend is not enabled" in stderr.lower(),
        f"expected descriptive seat or feature error, got:\n{stderr}",
    )
    session.require(list(directory.iterdir()) == [cache], "unexpected runtime files")
    print(f"Headless no-seat passed (exit={result.returncode}, stderr={stderr.strip()!r})")


CASES = {
    ("headless", "no-seat"): headless_no_seat,
}
