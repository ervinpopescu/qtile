"""Plugin seam for Phase 2 ``./tools/session`` cases.

Each case module defines ``CASES = {("<backend>", "<name>"): fn}`` where
``fn(directory, binary)`` mirrors the helpers in ``tools/session``.
"""

from collections.abc import Callable
import importlib
import pkgutil

CaseFn = Callable[..., None]


def load_cases() -> dict[tuple[str, str], CaseFn]:
    """Discover and merge ``CASES`` dicts from sibling modules in this package."""
    cases: dict[tuple[str, str], CaseFn] = {}
    for info in sorted(pkgutil.iter_modules(__path__), key=lambda item: item.name):
        if info.name.startswith("_"):
            continue
        module = importlib.import_module(f"{__name__}.{info.name}")
        extra = getattr(module, "CASES", None)
        if not isinstance(extra, dict):
            continue
        for key, fn in extra.items():
            if key in cases:
                raise RuntimeError(f"duplicate session case {key!r} in {info.name}")
            cases[key] = fn
    return cases
