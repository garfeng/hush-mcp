package main

import (
	"fmt"
	"net/http"
	"os"
	"strings"
)

func cmdCp(c *Client, opts *GlobalOptions, args []string) int {
	fs := newFlagSet("cp")
	noClobber := fs.Bool("n", false, "")
	if err := parseFlags(fs, args); err != nil {
		return failError(c, usageErr("cp: %v", err))
	}
	pos := fs.Args()
	if len(pos) != 2 {
		return failError(c, usageErr("cp requires <src> <dst>"))
	}
	data, err := callData(c, http.MethodPost, "/api/v1/fs/copy", map[string]any{
		"src":       resolveRemotePath(opts.Cwd, pos[0]),
		"dst":       resolveRemotePath(opts.Cwd, pos[1]),
		"overwrite": !*noClobber,
	})
	if err != nil {
		return failError(c, err)
	}
	c.emit(data, func(d map[string]any) {
		if getString(d, "type") == "directory" {
			fmt.Fprintf(os.Stdout, "cp: %s -> %s (%v files)\n", pos[0], pos[1], d["files_copied"])
		} else {
			fmt.Fprintf(os.Stdout, "cp: %s -> %s (%v bytes)\n", pos[0], pos[1], d["bytes"])
		}
	})
	return 0
}

func cmdMv(c *Client, opts *GlobalOptions, args []string) int {
	fs := newFlagSet("mv")
	noClobber := fs.Bool("n", false, "")
	if err := parseFlags(fs, args); err != nil {
		return failError(c, usageErr("mv: %v", err))
	}
	pos := fs.Args()
	if len(pos) != 2 {
		return failError(c, usageErr("mv requires <src> <dst>"))
	}
	data, err := callData(c, http.MethodPost, "/api/v1/fs/move", map[string]any{
		"src":       resolveRemotePath(opts.Cwd, pos[0]),
		"dst":       resolveRemotePath(opts.Cwd, pos[1]),
		"overwrite": !*noClobber,
	})
	if err != nil {
		return failError(c, err)
	}
	c.emit(data, func(d map[string]any) {
		fmt.Fprintf(os.Stdout, "mv: %s -> %s (%s)\n", pos[0], pos[1], getString(d, "type"))
	})
	return 0
}

func cmdMkdir(c *Client, opts *GlobalOptions, args []string) int {
	fs := newFlagSet("mkdir")
	_ = fs.Bool("p", true, "")
	if err := parseFlags(fs, args); err != nil {
		return failError(c, usageErr("mkdir: %v", err))
	}
	pos := fs.Args()
	if len(pos) == 0 {
		return failError(c, usageErr("mkdir requires at least one <dir>"))
	}
	var all []map[string]any
	for _, p := range pos {
		data, err := callData(c, http.MethodPost, "/api/v1/fs/mkdir", map[string]any{
			"path": resolveRemotePath(opts.Cwd, p),
		})
		if err != nil {
			return failError(c, err)
		}
		all = append(all, data)
	}
	if c.JSONMode {
		if len(all) == 1 {
			printJSON(all[0])
		} else {
			printJSON(map[string]any{"results": all})
		}
		return 0
	}
	for i, d := range all {
		status := "exists"
		if getBool(d, "created") {
			status = "created"
		}
		fmt.Fprintf(os.Stdout, "mkdir %s: %s\n", pos[i], status)
	}
	return 0
}

func cmdStat(c *Client, opts *GlobalOptions, args []string) int {
	fs := newFlagSet("stat")
	if err := parseFlags(fs, args); err != nil {
		return failError(c, usageErr("stat: %v", err))
	}
	pos := fs.Args()
	if len(pos) == 0 {
		return failError(c, usageErr("stat requires at least one <path>"))
	}
	var all []map[string]any
	for _, p := range pos {
		data, err := callData(c, http.MethodPost, "/api/v1/fs/stat", map[string]any{
			"path": resolveRemotePath(opts.Cwd, p),
		})
		if err != nil {
			return failError(c, err)
		}
		all = append(all, data)
	}
	if c.JSONMode {
		if len(all) == 1 {
			printJSON(all[0])
		} else {
			printJSON(map[string]any{"results": all})
		}
		return 0
	}
	for i, d := range all {
		fmt.Fprintln(os.Stdout, formatStatLine(pos[i], d))
	}
	return 0
}

func formatStatLine(label string, d map[string]any) string {
	if !getBool(d, "exists") {
		return fmt.Sprintf("%s: not found", label)
	}
	kind := getString(d, "type")
	if kind == "directory" {
		return fmt.Sprintf("%s: dir (%v entries) mtime=%s", label, d["entries"], getString(d, "modified_utc"))
	}
	parts := []string{fmt.Sprintf("%s: file %vB", label, d["size_bytes"])}
	if lines, ok := getNumber(d, "lines"); ok {
		parts = append(parts, fmt.Sprintf("%dL", int(lines)))
	}
	if sha := getString(d, "sha256"); sha != "" {
		if len(sha) > 12 {
			sha = sha[:12]
		}
		parts = append(parts, "sha:"+sha)
	}
	if mtime := getString(d, "modified_utc"); mtime != "" {
		parts = append(parts, "mtime="+mtime)
	}
	return strings.Join(parts, " | ")
}

func cmdWhich(c *Client, opts *GlobalOptions, args []string) int {
	fs := newFlagSet("which")
	if err := parseFlags(fs, args); err != nil {
		return failError(c, usageErr("which: %v", err))
	}
	pos := fs.Args()
	if len(pos) == 0 {
		return failError(c, usageErr("which requires at least one <command>"))
	}
	data, err := callData(c, http.MethodPost, "/api/v1/sys/which", map[string]any{"names": pos})
	if err != nil {
		return failError(c, err)
	}
	if c.JSONMode {
		printJSON(data)
		return 0
	}
	results, _ := data["results"].([]any)
	missing := 0
	for _, it := range results {
		m, _ := it.(map[string]any)
		name := getString(m, "name")
		p := getString(m, "path")
		if p == "" {
			fmt.Fprintf(os.Stdout, "%s: not found\n", name)
			missing++
		} else {
			fmt.Fprintf(os.Stdout, "%s: %s\n", name, p)
		}
	}
	if missing == len(results) && len(results) > 0 {
		return 1
	}
	return 0
}

func cmdSysinfo(c *Client, opts *GlobalOptions, args []string) int {
	data, err := callData(c, http.MethodGet, "/api/v1/sysinfo", nil)
	if err != nil {
		return failError(c, err)
	}
	c.emit(data, func(d map[string]any) {
		fmt.Fprint(os.Stdout, formatSysInfo(d))
	})
	return 0
}

func formatSysInfo(d map[string]any) string {
	var sb strings.Builder
	sb.WriteString(fmt.Sprintf("os=%s arch=%s machine=%s cores=%v",
		getString(d, "os"), getString(d, "arch"), getString(d, "machine"), d["logical_cores"]))
	if mem, ok := getNumber(d, "memory_gb"); ok && mem > 0 {
		sb.WriteString(fmt.Sprintf(" mem=%.1fGB", mem))
	}
	sb.WriteByte('\n')
	if cpu := getString(d, "cpu"); cpu != "" {
		sb.WriteString("cpu=" + cpu + "\n")
	}
	if rt := getString(d, "dotnet_runtime"); rt != "" {
		sb.WriteString("runtime=" + rt + "\n")
	}
	if drives, ok := d["drives"].([]any); ok && len(drives) > 0 {
		var parts []string
		for _, it := range drives {
			dm, _ := it.(map[string]any)
			parts = append(parts, fmt.Sprintf("%s(%s %.1f/%.1fGB free)",
				getString(dm, "name"), getString(dm, "format"), dm["free_gb"], dm["total_gb"]))
		}
		sb.WriteString("drives=" + strings.Join(parts, ", ") + "\n")
	}
	return sb.String()
}
