# A 1.1 Task written by a2a-go

`task.binpb` and `task.json` are one Task with every 1.1 field set, written
by the Go SDK's `release/v1.1` branch (commit 345db65) with protobuf-go's
`proto` and `protojson` packages.
`tests/go_interop.rs` checks that this crate reads both and writes the same
task back.

To make them again, put the program below in a module whose `go.mod` replaces
`github.com/a2aproject/a2a-go/v2` with a checkout of that branch, then run
`go run . write DIR`. `go run . read DIR` checks `DIR/rust-task.binpb` and
`DIR/rust-task.json`, which `cargo test -p a2a-pb --test go_interop` writes
to the directory in `A2A_GO_INTEROP_OUT` when that variable is set.

```go
// Writes a 1.1 Task as the Go SDK encodes it, or checks that a Task written
// by another SDK decodes to the same value.
//
//	go run . write DIR   writes DIR/task.binpb and DIR/task.json
//	go run . read DIR    reads DIR/rust-task.binpb and DIR/rust-task.json
package main

import (
	"fmt"
	"os"
	"path/filepath"
	"time"

	a2apb "github.com/a2aproject/a2a-go/v2/a2apb/v1"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/structpb"
	"google.golang.org/protobuf/types/known/timestamppb"
)

func at(s string) *timestamppb.Timestamp {
	t, err := time.Parse(time.RFC3339Nano, s)
	if err != nil {
		panic(err)
	}
	return timestamppb.New(t)
}

func text(s string) *a2apb.Part {
	return &a2apb.Part{Content: &a2apb.Part_Text{Text: s}}
}

func task() *a2apb.Task {
	meta, _ := structpb.NewStruct(map[string]any{"origin": "go"})
	user := &a2apb.Message{
		MessageId: "m1", ContextId: "ctx-1", TaskId: "task-1",
		Role: a2apb.Role_ROLE_USER, Parts: []*a2apb.Part{text("hello")},
	}
	agent := &a2apb.Message{
		MessageId: "m2", ContextId: "ctx-1", TaskId: "task-1",
		Role: a2apb.Role_ROLE_AGENT, Parts: []*a2apb.Part{text("working on it")},
	}
	return &a2apb.Task{
		Id:        "task-1",
		ContextId: "ctx-1",
		Status: &a2apb.TaskStatus{
			State:     a2apb.TaskState_TASK_STATE_WORKING,
			Message:   agent,
			Timestamp: at("2026-12-01T10:00:02Z"),
		},
		Artifacts: []*a2apb.Artifact{{
			ArtifactId: "a1", Name: "report", Description: "the report",
			Parts:           []*a2apb.Part{{Content: &a2apb.Part_Text{Text: "draft"}, MediaType: "text/plain", Filename: "report.txt"}},
			Extensions:      []string{"https://example.com/ext"},
			StartGeneration: 2, EndGeneration: 4,
			Role:      a2apb.Role_ROLE_AGENT,
			UpdatedAt: at("2026-12-01T10:00:03.250Z"),
		}},
		History: []*a2apb.Message{user, agent},
		Timeline: []*a2apb.TimelineEntry{
			{Entry: &a2apb.TimelineEntry_Message{Message: user}, Generation: 1, Timestamp: at("2026-12-01T10:00:00Z")},
			{Entry: &a2apb.TimelineEntry_Status{Status: &a2apb.TaskStatus{State: a2apb.TaskState_TASK_STATE_WORKING, Message: agent}}, Generation: 3, Timestamp: at("2026-12-01T10:00:02Z")},
		},
		Metadata:   meta,
		Generation: 5,
		UpdatedAt:  at("2026-12-01T10:00:03.250Z"),
		CreatedAt:  at("2026-12-01T10:00:00Z"),
	}
}

func run(mode, dir string) error {
	want := task()
	switch mode {
	case "write":
		bin, err := proto.MarshalOptions{Deterministic: true}.Marshal(want)
		if err != nil {
			return err
		}
		js, err := protojson.MarshalOptions{Multiline: true, Indent: "  "}.Marshal(want)
		if err != nil {
			return err
		}
		if err := os.WriteFile(filepath.Join(dir, "task.binpb"), bin, 0o644); err != nil {
			return err
		}
		return os.WriteFile(filepath.Join(dir, "task.json"), append(js, '\n'), 0o644)
	case "read":
		bin, err := os.ReadFile(filepath.Join(dir, "rust-task.binpb"))
		if err != nil {
			return err
		}
		var got a2apb.Task
		if err := proto.Unmarshal(bin, &got); err != nil {
			return fmt.Errorf("binary: %w", err)
		}
		if !proto.Equal(&got, want) {
			return fmt.Errorf("binary decodes to a different task:\n%v", &got)
		}
		js, err := os.ReadFile(filepath.Join(dir, "rust-task.json"))
		if err != nil {
			return err
		}
		got.Reset()
		if err := protojson.Unmarshal(js, &got); err != nil {
			return fmt.Errorf("json: %w", err)
		}
		if !proto.Equal(&got, want) {
			return fmt.Errorf("json decodes to a different task:\n%v", &got)
		}
		fmt.Println("the binary and JSON tasks both decode to the Go task")
		return nil
	}
	return fmt.Errorf("unknown mode %q", mode)
}

func main() {
	if len(os.Args) != 3 {
		fmt.Fprintln(os.Stderr, "usage: gointerop write|read DIR")
		os.Exit(2)
	}
	if err := run(os.Args[1], os.Args[2]); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
```
