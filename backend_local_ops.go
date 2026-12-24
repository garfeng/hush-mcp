package main

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"io"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"time"
)

func localRetryIO(fn func() error) error {
	delays := []time.Duration{50 * time.Millisecond, 100 * time.Millisecond, 200 * time.Millisecond, 400 * time.Millisecond}
	var err error
	for i := 0; i <= len(delays); i++ {
		if err = fn(); err == nil {
			return nil
		}
		if i < len(delays) {
			time.Sleep(delays[i])
		}
	}
	return err
}

func (c *Client) localFsCopy(req map[string]any) (any, *APIError, int) {
	srcRaw := getString(req, "src")
	dstRaw := getString(req, "dst")
	if srcRaw == "" || dstRaw == "" {
		return nil, &APIError{Code: "INVALID_REQUEST", Message: "copy requires src and dst"}, http.StatusBadRequest
	}
	overwrite := true
	if v, ok := req["overwrite"].(bool); ok {
		overwrite = v
	}
	src, sErr := c.resolveLocalPathChecked(srcRaw)
	if sErr != nil {
		return nil, sErr, http.StatusForbidden
	}
	dst, dErr := c.resolveLocalPathChecked(dstRaw)
	if dErr != nil {
		return nil, dErr, http.StatusForbidden
	}

	info, err := os.Stat(src)
	if err != nil {
		if os.IsNotExist(err) {
			return nil, &APIError{Code: "PATH_NOT_FOUND", Message: fmt.Sprintf("Source path does not exist: %s", src)}, http.StatusNotFound
		}
		return nil, &APIError{Code: "FS_ERROR", Message: err.Error()}, http.StatusInternalServerError
	}

	if !info.IsDir() {
		target := dst
		if di, derr := os.Stat(dst); derr == nil && di.IsDir() {
			target = filepath.Join(dst, filepath.Base(src))
		}
		if !overwrite {
			if _, serr := os.Stat(target); serr == nil {
				return nil, &APIError{Code: "ALREADY_EXISTS", Message: fmt.Sprintf("Destination already exists: %s", target)}, http.StatusConflict
			}
		}
		n, cerr := copyFileWithRetry(src, target)
		if cerr != nil {
			return nil, &APIError{Code: "COPY_FAILED", Message: cerr.Error()}, http.StatusInternalServerError
		}
		return map[string]any{"src": src, "dst": target, "type": "file", "bytes": n}, nil, http.StatusOK
	}

	count, cerr := copyDirRecursive(src, dst, overwrite)
	if cerr != nil {
		return nil, &APIError{Code: "COPY_FAILED", Message: cerr.Error()}, http.StatusInternalServerError
	}
	return map[string]any{"src": src, "dst": dst, "type": "directory", "files_copied": count}, nil, http.StatusOK
}

func copyFileWithRetry(src, dst string) (int64, error) {
	if err := os.MkdirAll(filepath.Dir(dst), 0o755); err != nil {
		return 0, err
	}
	var written int64
	err := localRetryIO(func() error {
		in, err := os.Open(src)
		if err != nil {
			return err
		}
		defer in.Close()
		out, err := os.Create(dst)
		if err != nil {
			return err
		}
		n, cerr := io.Copy(out, in)
		serr := out.Close()
		if cerr != nil {
			return cerr
		}
		if serr != nil {
			return serr
		}
		written = n
		return nil
	})
	return written, err
}

func copyDirRecursive(srcDir, dstDir string, overwrite bool) (int, error) {
	if err := os.MkdirAll(dstDir, 0o755); err != nil {
		return 0, err
	}
	entries, err := os.ReadDir(srcDir)
	if err != nil {
		return 0, err
	}
	count := 0
	for _, entry := range entries {
		s := filepath.Join(srcDir, entry.Name())
		d := filepath.Join(dstDir, entry.Name())
		if entry.IsDir() {
			n, err := copyDirRecursive(s, d, overwrite)
			if err != nil {
				return count, err
			}
			count += n
		} else {
			if !overwrite {
				if _, err := os.Stat(d); err == nil {
					continue
				}
			}
			if _, err := copyFileWithRetry(s, d); err != nil {
				return count, err
			}
			count++
		}
	}
	return count, nil
}

func (c *Client) localFsMove(req map[string]any) (any, *APIError, int) {
	srcRaw := getString(req, "src")
	dstRaw := getString(req, "dst")
	if srcRaw == "" || dstRaw == "" {
		return nil, &APIError{Code: "INVALID_REQUEST", Message: "move requires src and dst"}, http.StatusBadRequest
	}
	overwrite := true
	if v, ok := req["overwrite"].(bool); ok {
		overwrite = v
	}
	src, sErr := c.resolveLocalPathChecked(srcRaw)
	if sErr != nil {
		return nil, sErr, http.StatusForbidden
	}
	dst, dErr := c.resolveLocalPathChecked(dstRaw)
	if dErr != nil {
		return nil, dErr, http.StatusForbidden
	}

	info, err := os.Stat(src)
	if err != nil {
		if os.IsNotExist(err) {
			return nil, &APIError{Code: "PATH_NOT_FOUND", Message: fmt.Sprintf("Source path does not exist: %s", src)}, http.StatusNotFound
		}
		return nil, &APIError{Code: "FS_ERROR", Message: err.Error()}, http.StatusInternalServerError
	}

	target := dst
	kind := "file"
	if info.IsDir() {
		kind = "directory"
	} else if di, derr := os.Stat(dst); derr == nil && di.IsDir() {
		target = filepath.Join(dst, filepath.Base(src))
	}

	if err := os.MkdirAll(filepath.Dir(target), 0o755); err != nil {
		return nil, &APIError{Code: "MOVE_FAILED", Message: err.Error()}, http.StatusInternalServerError
	}
	if overwrite {
		if _, serr := os.Stat(target); serr == nil {
			_ = localRetryIO(func() error { return os.RemoveAll(target) })
		}
	}

	if err := localRetryIO(func() error { return os.Rename(src, target) }); err != nil {
		// Cross-volume fallback: copy + remove
		if info.IsDir() {
			if _, cerr := copyDirRecursive(src, target, overwrite); cerr != nil {
				return nil, &APIError{Code: "MOVE_FAILED", Message: cerr.Error()}, http.StatusInternalServerError
			}
		} else {
			if _, cerr := copyFileWithRetry(src, target); cerr != nil {
				return nil, &APIError{Code: "MOVE_FAILED", Message: cerr.Error()}, http.StatusInternalServerError
			}
		}
		_ = localRetryIO(func() error { return os.RemoveAll(src) })
	}

	return map[string]any{"src": src, "dst": target, "type": kind}, nil, http.StatusOK
}

func (c *Client) localFsMkdir(req map[string]any) (any, *APIError, int) {
	raw := getString(req, "path")
	if raw == "" {
		return nil, &APIError{Code: "INVALID_REQUEST", Message: "mkdir requires path"}, http.StatusBadRequest
	}
	full, sErr := c.resolveLocalPathChecked(raw)
	if sErr != nil {
		return nil, sErr, http.StatusForbidden
	}
	_, statErr := os.Stat(full)
	existed := statErr == nil
	if err := os.MkdirAll(full, 0o755); err != nil {
		return nil, &APIError{Code: "MKDIR_FAILED", Message: err.Error()}, http.StatusInternalServerError
	}
	return map[string]any{"path": full, "created": !existed}, nil, http.StatusOK
}

func (c *Client) localFsStat(req map[string]any) (any, *APIError, int) {
	raw := getString(req, "path")
	if raw == "" {
		return nil, &APIError{Code: "INVALID_REQUEST", Message: "stat requires path"}, http.StatusBadRequest
	}
	full, sErr := c.resolveLocalPathChecked(raw)
	if sErr != nil {
		return nil, sErr, http.StatusForbidden
	}
	info, err := os.Stat(full)
	if err != nil {
		if os.IsNotExist(err) {
			return map[string]any{"path": full, "exists": false, "type": "none"}, nil, http.StatusOK
		}
		return nil, &APIError{Code: "FS_ERROR", Message: err.Error()}, http.StatusInternalServerError
	}
	if info.IsDir() {
		entries, _ := os.ReadDir(full)
		return map[string]any{
			"path":         full,
			"exists":       true,
			"type":         "directory",
			"entries":      len(entries),
			"modified_utc": info.ModTime().UTC().Format(time.RFC3339),
		}, nil, http.StatusOK
	}
	out := map[string]any{
		"path":         full,
		"exists":       true,
		"type":         "file",
		"size_bytes":   info.Size(),
		"modified_utc": info.ModTime().UTC().Format(time.RFC3339),
	}
	if info.Size() <= 4*1024*1024 {
		if b, rerr := os.ReadFile(full); rerr == nil {
			sum := sha256.Sum256(b)
			out["sha256"] = hex.EncodeToString(sum[:])
			if bytes.IndexByte(b, 0) < 0 {
				lines := bytes.Count(b, []byte{'\n'})
				if len(b) > 0 && b[len(b)-1] != '\n' {
					lines++
				}
				out["lines"] = lines
			}
		}
	}
	return out, nil, http.StatusOK
}

func (c *Client) localSysWhich(req map[string]any) (any, *APIError, int) {
	rawNames, _ := req["names"].([]any)
	results := make([]map[string]any, 0, len(rawNames))
	for _, it := range rawNames {
		name := strings.TrimSpace(fmt.Sprint(it))
		if name == "" {
			continue
		}
		found, err := exec.LookPath(name)
		if err != nil {
			results = append(results, map[string]any{"name": name, "path": ""})
		} else {
			if abs, aerr := filepath.Abs(found); aerr == nil {
				found = abs
			}
			results = append(results, map[string]any{"name": name, "path": found})
		}
	}
	return map[string]any{"results": results}, nil, http.StatusOK
}

func (c *Client) localSysInfo() (any, *APIError, int) {
	host, _ := os.Hostname()
	cpu := strings.TrimSpace(os.Getenv("PROCESSOR_IDENTIFIER"))
	return map[string]any{
		"os":            runtime.GOOS,
		"arch":          runtime.GOARCH,
		"machine":       host,
		"cpu":           cpu,
		"logical_cores": runtime.NumCPU(),
		"cwd":           c.localBaseCwd(),
	}, nil, http.StatusOK
}
