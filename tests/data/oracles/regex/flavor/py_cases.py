# Ground truth from Python `re` (what visual-regexp-steroids' regexp.py runs) for the vr flavour tests.
import re, json, sys
VR = "(?im)"   # the user's vr/default-regexp-modifiers (:I t :M t :S nil)
texts = [
    "Foo foo FOO fooBar\nbar_baz bar-baz 123 4.5\n  indented line\nthe the end\n",
    "défaut Éclair ÉCLAIR straße STRASSE K k ſ s\nx=1; y = 22; z  =  333\n",
    "(defun foo-bar (x) x)\n(defun baz () nil)\n(defvar qux 1)\nfoo(bar) foo [bar]\n",
    "aaa ab abab\nline\n\nlast",
]
pats = [
    r"foo", r"\bfoo\b", r"(?<=\(defun )[\w-]+", r"(?<!-)bar(?=-)", r"\b(\w+) \1\b", r"(?P<w>\w+)\s+(?P=w)",
    r"^\s+\w+", r"\w+$", r"\d+\.\d+", r"[^\n]*end", r"\s+", r"x\s*=\s*\d+", r"(?s)line.*last", r"(a)?b",
    r"(?P<k>\w+)\s*=\s*(?P<v>\d+)", r"\Z", r"(?:ab){,2}", r"a{", r"[[]bar]", r"(\()?foo(?(1)\))", r"(?>a+)b",
    r"a*+b", r"(?x) foo  \s+ # comment\n bar", r"(?a)\w+", r"é\w*", r"x*", r"\x41|é|\U0001F600", r"[\w-]+$",
    r"(?-i:Foo)", r"\B", r"(?#note)foo", r"(?P<n>a)|b(?(n)c|d)",
]
templates = [r"<\g<0>>", r"\1-\1", r"\g<w>!", r"[\g<k>:\g<v>]", r"\n\t\\", r"$1 \$ $$", r"x\&y", r"\g<1>0", r"\1", r"done"]
out = {"vr_prefix": VR, "texts": texts, "pats": pats, "templates": templates, "cases": []}
for pat in pats:
    full = VR + pat if not pat.startswith("(?") or pat.startswith("(?P") or pat.startswith("(?<") or pat.startswith("(?:") or pat.startswith("(?>") or pat.startswith("(?#") else pat
    # flags like (?s)/(?x)/(?a)/(?-i: must stay at the start in Python 3.11+: merge with the vr prefix
    if pat.startswith(("(?s)", "(?x)", "(?a)")):
        full = "(?im" + pat[2:]
    for ti, text in enumerate(texts):
        case = {"pat": pat, "full": full, "text": ti}
        try:
            rx = re.compile(full)
            ms = list(rx.finditer(text))
            # spans as UTF-8 byte offsets
            b = lambda i: len(text[:i].encode())
            case["spans"] = [[b(m.start()), b(m.end())] for m in ms]
            case["groups"] = [[[b(m.start(g)), b(m.end(g))] if m.start(g) >= 0 else None for g in range(1, rx.groups + 1)] for m in ms]
            exp = {}
            for t in templates:
                try:
                    exp[t] = [m.expand(t) for m in ms]
                except Exception as e:
                    exp[t] = "ERR " + type(e).__name__
            case["expand"] = exp
        except re.error as e:
            case["error"] = str(e)
        out["cases"].append(case)
json.dump(out, open("py_cases.json", "w"), ensure_ascii=False)
print(len(out["cases"]), "cases;", sum(1 for c in out["cases"] if "error" in c), "pattern errors")
