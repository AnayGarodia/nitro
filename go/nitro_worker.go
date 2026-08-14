// nitro's Go worker: the Go counterpart of python/nitro_worker and
// js/nitro_worker.mjs, speaking the exact same JSON-line protocol over
// stdin/stdout to the same Rust daemon.
//
// ## What is the same
//
// One warm process per project, commands in ({"cmd":"run_tests",...}), one
// response line out per command (results, coverage, import_coverage, error,
// missing_test_ids, collected_test_ids). The daemon's selection, caching,
// quarantine, and attribution code neither knows nor cares which runtime
// produced the response.
//
// ## What is deliberately different: package-level test ids, go-list coverage
//
// A "test id" here is a PACKAGE's module-relative directory (e.g.
// "internal/util"), not a file or a case. Go compiles and runs tests per
// package, `go test`'s own build/result caching is package-granular, and
// per-test dependency tracing doesn't exist without instrumentation Go
// users would not accept. "Coverage" is the package's transitive
// dependency closure read off `go list -deps` -- module-local packages
// only, their source files reported at line 1 (absent block data means
// whole-file granularity to the daemon, exactly the contract package-level
// ids want). The failing CASE is still named to the agent: `go test -json`
// events carry per-test names and output, which land in failure_detail.
//
// ## The safety invariant, carried over
//
// Everything uncertain degrades toward running more. A dependency `go list`
// missed leaves a package's coverage smaller, which only makes the daemon's
// unknown-file fallback more eager. import_coverage is sent empty: the
// daemon reads absence as "never measured", disabling the only mechanism
// that can SKIP a covering test on a changed file. Missing test ids are
// reported only on positive evidence (the directory is gone), never on a
// failed run.
//
// This process stays warm for the protocol loop, but each run shells out to
// `go test` -- Go has no interpreter to keep warm; the warmth that matters
// is Go's own build cache, which the repeated `go test` invocations share.
// The worker is executed with the TARGET project's own toolchain
// (`go run <this file>`), so nitro ships no Go dependency of its own; the
// file has stdlib imports only, which is what lets `go run` compile it as
// an ad-hoc package inside any module.
package main

import (
	"bufio"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
)

type command struct {
	Cmd         string   `json:"cmd"`
	TestIDs     []string `json:"test_ids"`
	CollectOnly bool     `json:"collect_only"`
	ExtraArgs   []string `json:"extra_args"`
}

type testResult struct {
	ID            string  `json:"id"`
	Passed        bool    `json:"passed"`
	DurationMs    int64   `json:"duration_ms"`
	FailureDetail *string `json:"failure_detail"`
	Executed      bool    `json:"executed"`
}

type response struct {
	Results          []testResult             `json:"results"`
	Coverage         map[string]map[string][]int `json:"coverage"`
	ImportCoverage   map[string]interface{}   `json:"import_coverage"`
	Error            *string                  `json:"error"`
	MissingTestIDs   []string                 `json:"missing_test_ids"`
	CollectedTestIDs []string                 `json:"collected_test_ids"`
}

func emptyResponse() response {
	return response{
		Results:        []testResult{},
		Coverage:       map[string]map[string][]int{},
		ImportCoverage: map[string]interface{}{},
		MissingTestIDs: []string{},
	}
}

func errorResponse(message string) response {
	r := emptyResponse()
	r.Error = &message
	return r
}

// One `go list` shape shared by collection and coverage: every package in
// the module, its dir, its files, its deps.
type listedPackage struct {
	ImportPath  string
	Dir         string
	GoFiles     []string
	TestGoFiles []string
	XTestGoFiles []string
	Deps        []string
	Module      *struct{ Main bool }
}

func listPackages(root string) (map[string]listedPackage, error) {
	cmd := exec.Command("go", "list", "-e", "-test=false", "-json", "./...")
	cmd.Dir = root
	out, err := cmd.Output()
	if err != nil {
		stderr := ""
		if exitErr, ok := err.(*exec.ExitError); ok {
			stderr = string(exitErr.Stderr)
		}
		return nil, fmt.Errorf("go list failed: %v %s", err, stderr)
	}
	packages := map[string]listedPackage{}
	decoder := json.NewDecoder(strings.NewReader(string(out)))
	for decoder.More() {
		var p listedPackage
		if err := decoder.Decode(&p); err != nil {
			return nil, fmt.Errorf("go list output unparseable: %v", err)
		}
		packages[p.ImportPath] = p
	}
	return packages, nil
}

func relDir(root, dir string) string {
	rel, err := filepath.Rel(root, dir)
	if err != nil {
		return dir
	}
	return filepath.ToSlash(rel)
}

// Module-local source files of a package, module-relative, line 1 each.
func packageFiles(root string, p listedPackage, includeTests bool) []string {
	var names []string
	names = append(names, p.GoFiles...)
	if includeTests {
		names = append(names, p.TestGoFiles...)
		names = append(names, p.XTestGoFiles...)
	}
	files := make([]string, 0, len(names))
	for _, name := range names {
		files = append(files, filepath.ToSlash(filepath.Join(relDir(root, p.Dir), name)))
	}
	return files
}

// go test -json event stream shape.
type testEvent struct {
	Action  string
	Package string
	Test    string
	Elapsed float64
	Output  string
}

func runTests(root string, testIDs []string, collectOnly bool) response {
	resp := emptyResponse()
	packages, err := listPackages(root)
	if err != nil {
		return errorResponse(err.Error())
	}
	// dir (module-relative) -> package, for id resolution both ways.
	byDir := map[string]listedPackage{}
	for _, p := range packages {
		byDir[relDir(root, p.Dir)] = p
	}

	testPackages := func() []string {
		dirs := []string{}
		for dir, p := range byDir {
			if len(p.TestGoFiles) > 0 || len(p.XTestGoFiles) > 0 {
				dirs = append(dirs, dir)
			}
		}
		sort.Strings(dirs)
		return dirs
	}

	if collectOnly {
		resp.CollectedTestIDs = testPackages()
		return resp
	}

	var targets []string
	if testIDs == nil {
		targets = testPackages()
	} else {
		for _, id := range testIDs {
			if _, ok := byDir[filepath.ToSlash(id)]; ok {
				targets = append(targets, filepath.ToSlash(id))
			} else if info, err := os.Stat(filepath.Join(root, id)); err == nil && info.IsDir() {
				// Exists but go list doesn't know it (new package since the
				// list): run it anyway -- running more is the safe reading.
				targets = append(targets, filepath.ToSlash(id))
			} else {
				// Positive evidence only: the directory is gone, so the
				// daemon may prune it.
				resp.MissingTestIDs = append(resp.MissingTestIDs, id)
			}
		}
	}
	if len(targets) == 0 {
		return resp
	}

	args := []string{"test", "-json"}
	for _, dir := range targets {
		args = append(args, "./"+dir)
	}
	cmd := exec.Command("go", args...)
	cmd.Dir = root
	out, runErr := cmd.Output()
	var stderrText string
	if exitErr, ok := runErr.(*exec.ExitError); ok {
		stderrText = string(exitErr.Stderr)
		runErr = nil // nonzero exit = failures, which the events describe
	}
	if runErr != nil {
		return errorResponse(fmt.Sprintf("go test failed to run: %v", runErr))
	}

	type packageOutcome struct {
		action   string
		elapsed  float64
		failures []string
		sawTest  bool
	}
	outcomes := map[string]*packageOutcome{}
	failingTestOutput := map[string][]string{} // "pkg\x00test" -> output lines
	decoder := json.NewDecoder(strings.NewReader(string(out)))
	for decoder.More() {
		var event testEvent
		if err := decoder.Decode(&event); err != nil {
			break
		}
		if event.Package == "" {
			continue
		}
		if outcomes[event.Package] == nil {
			outcomes[event.Package] = &packageOutcome{}
		}
		o := outcomes[event.Package]
		if event.Test != "" {
			key := event.Package + "\x00" + event.Test
			switch event.Action {
			case "output":
				failingTestOutput[key] = append(failingTestOutput[key], event.Output)
			case "fail":
				o.sawTest = true
				detail := strings.Join(failingTestOutput[key], "")
				o.failures = append(o.failures, fmt.Sprintf("%s\n%s", event.Test, strings.TrimSpace(detail)))
			case "pass":
				o.sawTest = true
				delete(failingTestOutput, key)
			case "skip":
				delete(failingTestOutput, key)
			}
			continue
		}
		switch event.Action {
		case "pass", "fail", "skip":
			o.action = event.Action
			o.elapsed = event.Elapsed
		case "output":
			// Package-level output: kept only if the package ends up failing
			// with no named test (build failures, TestMain crashes).
			key := event.Package + "\x00"
			failingTestOutput[key] = append(failingTestOutput[key], event.Output)
		}
	}

	for importPath, o := range outcomes {
		p, known := packages[importPath]
		id := importPath
		if known {
			id = relDir(root, p.Dir)
		}
		passed := o.action == "pass"
		var detail *string
		if !passed && o.action != "skip" {
			text := strings.Join(o.failures, "\n\n")
			if text == "" {
				text = strings.TrimSpace(strings.Join(failingTestOutput[importPath+"\x00"], ""))
			}
			if text == "" && stderrText != "" {
				text = strings.TrimSpace(stderrText)
			}
			if len(text) > 20000 {
				text = text[:20000] + "\n... (truncated)"
			}
			detail = &text
		}
		resp.Results = append(resp.Results, testResult{
			ID:            id,
			Passed:        passed,
			DurationMs:    int64(o.elapsed * 1000),
			FailureDetail: detail,
			// A skipped package ([no test files], or every test skipped)
			// was collected-but-not-executed: the daemon must not cache it
			// as a confirmed pass. A failed package always counts as
			// executed even when no individual test ran (build failure IS
			// the verdict).
			Executed: o.sawTest || o.action == "fail",
		})

		if !known {
			continue
		}
		// Coverage: the package's own files (tests included) plus every
		// module-local package in its transitive dependency closure.
		files := map[string][]int{}
		for _, f := range packageFiles(root, p, true) {
			files[f] = []int{1}
		}
		for _, dep := range p.Deps {
			dp, ok := packages[dep]
			if !ok || dp.Module == nil {
				continue // stdlib or outside the module
			}
			for _, f := range packageFiles(root, dp, false) {
				files[f] = []int{1}
			}
		}
		resp.Coverage[id] = files
	}
	sort.Slice(resp.Results, func(i, j int) bool { return resp.Results[i].ID < resp.Results[j].ID })
	return resp
}

func main() {
	root, err := os.Getwd()
	if err != nil {
		panic(err)
	}
	scanner := bufio.NewScanner(os.Stdin)
	scanner.Buffer(make([]byte, 1024*1024), 64*1024*1024)
	writer := bufio.NewWriter(os.Stdout)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" {
			continue
		}
		var cmd command
		var resp response
		if err := json.Unmarshal([]byte(line), &cmd); err != nil {
			resp = errorResponse(fmt.Sprintf("unparseable command: %v", err))
		} else if cmd.Cmd != "run_tests" {
			resp = errorResponse(fmt.Sprintf("unknown command: %s", cmd.Cmd))
		} else if len(cmd.ExtraArgs) > 0 {
			// Extra runner args are pytest-shaped today (-k EXPR, -x); go
			// test's flags mean different things, so refuse loudly rather
			// than silently running MORE than the caller filtered for.
			resp = errorResponse(fmt.Sprintf(
				"the go worker does not support extra runner arguments yet (got: %s); name package directories instead",
				strings.Join(cmd.ExtraArgs, " ")))
		} else {
			resp = runTests(root, cmd.TestIDs, cmd.CollectOnly)
		}
		encoded, err := json.Marshal(resp)
		if err != nil {
			encoded, _ = json.Marshal(errorResponse(fmt.Sprintf("response serialization failed: %v", err)))
		}
		writer.Write(encoded)
		writer.WriteByte('\n')
		writer.Flush()
	}
	// stdin EOF is the daemon's shutdown signal, same as the other workers.
}
