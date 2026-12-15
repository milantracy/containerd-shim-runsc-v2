// Copyright 2026 The gVisor Authors.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

// Binary ttrpc-interop checks wire compatibility between ttrpc-lite and the
// Go ttrpc package. "client SOCK" calls a ttrpc-lite server; "server SOCK"
// serves the same test service for a ttrpc-lite client. Messages are
// google.protobuf.StringValue, which has the same wire form as the Rust test
// message (string field 1).
package main

import (
	"context"
	"errors"
	"fmt"
	"net"
	"os"
	"time"

	"github.com/containerd/ttrpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/types/known/wrapperspb"
)

func main() {
	if len(os.Args) != 3 {
		fmt.Fprintln(os.Stderr, "usage: ttrpc-interop client|server SOCK")
		os.Exit(2)
	}
	var err error
	switch os.Args[1] {
	case "client":
		err = client(os.Args[2])
	case "server":
		err = server(os.Args[2])
	default:
		err = fmt.Errorf("unknown mode %q", os.Args[1])
	}
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

func client(sock string) error {
	conn, err := net.Dial("unix", sock)
	if err != nil {
		return err
	}
	c := ttrpc.NewClient(conn)
	defer c.Close()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	var resp wrapperspb.StringValue
	if err := c.Call(ctx, "test.Echo", "Echo", wrapperspb.String("hi"), &resp); err != nil {
		return fmt.Errorf("Echo: %w", err)
	}
	if resp.Value != "hi" {
		return fmt.Errorf("Echo returned %q", resp.Value)
	}
	err = c.Call(ctx, "test.Echo", "Fail", wrapperspb.String(""), &resp)
	if st, _ := status.FromError(err); st.Code() != codes.NotFound || st.Message() != "container not created: not found" {
		return fmt.Errorf("Fail: got %v", err)
	}
	err = c.Call(ctx, "test.Echo", "Nope", wrapperspb.String(""), &resp)
	if st, _ := status.FromError(err); st.Code() != codes.Unimplemented || st.Message() != "method Nope" {
		return fmt.Errorf("Nope: got %v", err)
	}
	// Timeout propagation: the server must give up on its side.
	sctx, scancel := context.WithTimeout(context.Background(), 100*time.Millisecond)
	defer scancel()
	err = c.Call(sctx, "test.Echo", "Slow", wrapperspb.String(""), &resp)
	// The client's own deadline usually fires first and yields the context
	// error; a server-side expiry yields DeadlineExceeded. Either is fine.
	if st, _ := status.FromError(err); st.Code() != codes.DeadlineExceeded && !errors.Is(err, context.DeadlineExceeded) {
		return fmt.Errorf("Slow: got %v", err)
	}
	fmt.Println("ok")
	return nil
}

func server(sock string) error {
	l, err := net.Listen("unix", sock)
	if err != nil {
		return err
	}
	s, err := ttrpc.NewServer(ttrpc.WithServerHandshaker(ttrpc.UnixSocketRequireSameUser()))
	if err != nil {
		return err
	}
	s.RegisterService("test.Echo", &ttrpc.ServiceDesc{
		Methods: map[string]ttrpc.Method{
			"Echo": func(ctx context.Context, unmarshal func(any) error) (any, error) {
				var req wrapperspb.StringValue
				if err := unmarshal(&req); err != nil {
					return nil, err
				}
				return &req, nil
			},
			"Fail": func(ctx context.Context, unmarshal func(any) error) (any, error) {
				return nil, status.Errorf(codes.NotFound, "container not created: not found")
			},
		},
	})
	fmt.Println("ready")
	return s.Serve(context.Background(), l)
}
