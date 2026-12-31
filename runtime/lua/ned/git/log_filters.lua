-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Log and Log refresh must be able to edit the same filters.
return {
  switches = {
    { "-D", "--simplify-by-decoration", "Show branch tips, tags and connecting commits" },
    { "-f", "--follow", "Follow renames in file logs" },
    { "-r", "--reverse", "Reverse order", exclusive = "traversal" },
    { "-g", "--graph", "Show graph", exclusive = "traversal" },
    { "-c", "--no-color", "Draw graph without colors" },
    { "-d", "--decorate", "Show refnames" },
    { "-p", "--patch", "Show diffs" },
    { "-s", "--stat", "Show diffstats" },
    { "=p", "--first-parent", "Only the main line (keeps the graph narrow)" },
    { "=m", "--no-merges", "Skip merge commits", exclusive = "merges" },
    { "=M", "--merges", "Show only merge commits", exclusive = "merges" },
    { "-i", "--regexp-ignore-case", "Ignore case in patterns", detail = 7 },
    { "-I", "--invert-grep", "Exclude matching messages", detail = 7 },
    { "/s", "--sparse", "Show all visited commits", detail = 6, exclusive = "density" },
    { "/d", "--dense", "Show only commits changing selected paths", detail = 7, exclusive = "density" },
    { "/a", "--ancestry-path", "Only commits on the ancestry path of a range", detail = 7 },
    { "/f", "--full-history", "Follow all parents of merges", detail = 6 },
    { "/m", "--simplify-merges", "Simplify merges in full history", detail = 7 },
  },
  options = {
    { "-n", "--max-count=", "Limit number of commits" },
    { "-A", "--author=", "Limit to author", source = "git-log-authors", multi = true },
    { "=s", "--since=", "Show commits since", detail = 7 },
    { "=u", "--until=", "Show commits until", detail = 7 },
    { "-F", "--grep=", "Search messages" },
    { "-G", "-G", "Search changes", attached = true, exclusive = "search" },
    { "-S", "-S", "Search occurrences", attached = true, exclusive = "search" },
    { "-L", "-L", "Trace lines (start,end:file or :function:file)", attached = true },
    { "=g", "--graph-lane-limit=", "Limit graph lanes (Git 2.55+)", detail = 5 },
    { "-o", "Order commits by", id = "order", switches = { "--topo-order", "--author-date-order", "--date-order" } },
    { "--", "--", "Limit to files", files = true, source = "git-files" },
  },
}
