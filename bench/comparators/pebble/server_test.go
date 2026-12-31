package main

import (
	"bufio"
	"context"
	"errors"
	"io"
	"net"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/cockroachdb/pebble/v2"
)

func start(t *testing.T, dir, fsync string) (string, func()) {
	t.Helper()
	s, err := open(config{dir: dir, fsync: fsync, fsyncInterval: 10 * time.Millisecond,
		memtableMB: 4, cacheMB: 8, blockKB: 4, bloomBits: 10})
	if err != nil {
		t.Fatal(err)
	}
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	go func() { _ = s.serve(listener) }()
	return listener.Addr().String(), func() {
		_ = listener.Close()
		if err := s.close(); err != nil {
			t.Fatal(err)
		}
	}
}

func command(args ...string) string {
	var b strings.Builder
	b.WriteString("*" + strconv.Itoa(len(args)) + "\r\n")
	for _, a := range args {
		b.WriteString("$" + strconv.Itoa(len(a)) + "\r\n" + a + "\r\n")
	}
	return b.String()
}

func exchange(t *testing.T, addr, send, want string) {
	t.Helper()
	conn, err := net.Dial("tcp", addr)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if err := conn.SetDeadline(time.Now().Add(10 * time.Second)); err != nil {
		t.Fatal(err)
	}
	if _, err := conn.Write([]byte(send)); err != nil {
		t.Fatal(err)
	}
	got := make([]byte, len(want))
	if _, err := io.ReadFull(conn, got); err != nil || string(got) != want {
		t.Fatalf("got %q (%v), want %q", got, err, want)
	}
}

func TestPipelineAndRestart(t *testing.T) {
	for _, fsync := range []string{"always", "interval"} {
		t.Run(fsync, func(t *testing.T) {
			dir := t.TempDir()
			addr, stop := start(t, dir, fsync)
			exchange(t, addr,
				"PING\r\n"+command("GET", "a")+command("SET", "a", "1")+command("GET", "a")+
					command("SET", "b", "2")+command("DEL", "a", "a", "x")+command("GET", "a")+
					command("NOPE"),
				"+PONG\r\n$-1\r\n+OK\r\n$1\r\n1\r\n+OK\r\n:1\r\n$-1\r\n"+
					"-ERR unknown command or wrong arguments\r\n")
			stop()

			addr, stop = start(t, dir, fsync)
			defer stop()
			exchange(t, addr, command("GET", "a")+command("GET", "b"), "$-1\r\n$1\r\n2\r\n")
		})
	}
}

// The garbage collector's work counts as Pebble's CPU, so reading a command
// must not allocate once the connection has its buffers.
func TestReadingACommandAllocatesNothing(t *testing.T) {
	send := command("SET", "key:000000000010", strings.Repeat("v", 512))
	source := strings.NewReader(send)
	in := bufio.NewReaderSize(source, 64<<10)
	var buffers reader
	allocations := testing.AllocsPerRun(100, func() {
		source.Reset(send)
		in.Reset(source)
		args, err := buffers.read(in)
		if err != nil || len(args) != 3 || len(args[2]) != 512 {
			t.Fatalf("read %d arguments: %v", len(args), err)
		}
	})
	if allocations != 0 {
		t.Fatalf("%v allocations for each command", allocations)
	}
}

// The comparison of the absent-key scenario assumes that a GET asks the filter.
func TestAGetOfAnAbsentKeyUsesTheFilter(t *testing.T) {
	s, err := open(config{dir: t.TempDir(), fsync: "interval", fsyncInterval: time.Second,
		memtableMB: 4, cacheMB: 8, blockKB: 4, bloomBits: 10})
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if err := s.close(); err != nil {
			t.Fatal(err)
		}
	}()
	for i := 0; i < 1000; i += 2 {
		if err := s.db.Set([]byte("key:"+strconv.Itoa(1000+i)), []byte("v"), pebble.NoSync); err != nil {
			t.Fatal(err)
		}
	}
	if err := s.db.Flush(); err != nil {
		t.Fatal(err)
	}
	for i := 1; i < 1000; i += 2 {
		_, _, err := s.db.Get([]byte("key:" + strconv.Itoa(1000+i)))
		if !errors.Is(err, pebble.ErrNotFound) {
			t.Fatal(err)
		}
	}
	if hits := s.db.Metrics().Filter.Hits; hits < 400 {
		t.Fatalf("the filter ruled out %d of 500 absent keys", hits)
	}
}

// What summary.md says about Pebble's reads: its Get skips a table by the
// filter in the upper levels and not in the last one.
func TestReadsUseTheBloomFilterAboveTheLastLevel(t *testing.T) {
	s, err := open(config{dir: t.TempDir(), fsync: "interval", fsyncInterval: time.Second,
		memtableMB: 4, cacheMB: 8, blockKB: 4, bloomBits: 10})
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if err := s.close(); err != nil {
			t.Fatal(err)
		}
	}()
	for i := 0; i < 2000; i += 2 {
		if err := s.db.Set([]byte("key:"+strconv.Itoa(100000+i)), []byte("v"), pebble.NoSync); err != nil {
			t.Fatal(err)
		}
	}
	if err := s.db.Flush(); err != nil {
		t.Fatal(err)
	}
	// Absent keys inside the range of the table, so that only its filter can
	// rule them out. Returns how many reads it did.
	ruledOut := func() int64 {
		before := s.db.Metrics().Filter.Hits
		for i := 1; i < 2000; i += 2 {
			_, closer, err := s.db.Get([]byte("key:" + strconv.Itoa(100000+i)))
			if !errors.Is(err, pebble.ErrNotFound) {
				t.Fatalf("key %d: %v", i, err)
			}
			if closer != nil {
				_ = closer.Close()
			}
		}
		return s.db.Metrics().Filter.Hits - before
	}
	if hits := ruledOut(); hits < 900 {
		t.Fatalf("the filter ruled out %d of 1000 absent keys", hits)
	}
	if err := s.db.Compact(context.Background(), []byte("key:"), []byte("key;"), false); err != nil {
		t.Fatal(err)
	}
	if hits := ruledOut(); hits != 0 {
		t.Fatalf("the filter of the last level now rules out %d keys: update the claim", hits)
	}
}
