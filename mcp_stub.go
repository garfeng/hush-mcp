//go:build nomcp

package main

import (
	"fmt"
	"os"
)

func cmdMCP(_ *GlobalOptions, _ []string) int {
	fmt.Fprintln(os.Stderr, "lsh mcp: MCP server support is not included in this lite (-tags nomcp) build; use the full lsh binary.")
	return 2
}
