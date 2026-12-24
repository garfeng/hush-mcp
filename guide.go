package main

import (
	_ "embed"
	"fmt"
)

//go:embed AGENT_USAGE.md
var agentGuideText string

func printAgentGuide() {
	fmt.Print(agentGuideText)
}
