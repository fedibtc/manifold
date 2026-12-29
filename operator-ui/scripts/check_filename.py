"""The file naming convention (docs/clean-code.md section 1), for gate.py and claude_hook.py:
components PascalCase.tsx, hooks useCamelCase.ts, other files camelCase.ts, folders kebab-case.
"""

from __future__ import annotations

import re
from pathlib import PurePath

CONVENTION = (
    "components PascalCase.tsx (CheckoutSummary.tsx) · hooks useCamelCase.ts (useCheckout.ts)"
    " · folders kebab-case (checkout-summary/) · e2e specs kebab-case · other files camelCase.ts"
)
# Names that frameworks reserve (the Next.js app router etc.).
RESERVED = re.compile(
    r"(page|layout|loading|error|global-error|not-found|template|default|route|middleware|instrumentation|head|index)"
    r"\.[jt]sx?"
)
KEBAB_CASE = re.compile(r"[a-z0-9]+(-[a-z0-9]+)*")
PASCAL_CASE = re.compile(r"[A-Z][a-zA-Z0-9]*")
CAMEL_CASE = re.compile(r"[a-z][a-zA-Z0-9]*")
COMPONENT_SUFFIXES = {".tsx", ".jsx", ".test.tsx", ".spec.tsx", ".test.jsx", ".spec.jsx", ".stories.tsx"}
MODULE_SUFFIXES = {".ts", ".js", ".mjs", ".test.ts", ".spec.ts", ".test.js", ".spec.js"}


def pascal_case(name: str) -> str:
    return re.sub(r"(^|[-_])([a-z])", lambda match: match[2].upper(), name)


def camel_case(name: str) -> str:
    joined = re.sub(r"[-_]([a-z])", lambda match: match[1].upper(), name)
    return joined[:1].lower() + joined[1:]


def kebab_case(name: str) -> str:
    return re.sub(r"[A-Z]", lambda match: "-" + match[0].lower(), name).lstrip("-").replace("_", "-")


def broken_rule(path: PurePath) -> str | None:
    name = path.name
    if RESERVED.fullmatch(name) or ".config." in name or name.startswith(".") or name.endswith(".d.ts"):
        return None
    stem, dot, rest = name.partition(".")
    suffix = dot + rest

    folders = path.parts[:-1]
    if name.endswith(".e2e.ts") or "e2e" in folders:
        if KEBAB_CASE.fullmatch(stem):
            return None
        return "e2e specs are kebab-case named for the journey: checkout-with-valid-cart.e2e.ts"

    if suffix in COMPONENT_SUFFIXES:
        # A hook may be a .tsx file too: useCheckout.tsx.
        if not PASCAL_CASE.fullmatch(stem) and not re.fullmatch(r"use[A-Z][a-zA-Z0-9]*", stem):
            return f"component files are PascalCase: {pascal_case(stem)}.tsx"
    elif suffix in MODULE_SUFFIXES and not CAMEL_CASE.fullmatch(stem):
        return f"non-component files are camelCase: {camel_case(stem)}.ts"

    for folder in folders:
        # __tests__, dot folders, and Next.js [param], (group) and @slot.
        if folder.startswith(("__", ".", "[", "(", "@", "/")) or folder == "node_modules":
            continue
        if not KEBAB_CASE.fullmatch(folder):
            return f"folder '{folder}' must be kebab-case: {kebab_case(folder)}"
    return None


def filename_problem(path: str) -> str | None:
    """What is wrong with the name of the file `path`, or None."""
    rule = broken_rule(PurePath(path))
    return rule and f"Filename violation: {path}\n  {rule}\n  Convention: {CONVENTION}"
