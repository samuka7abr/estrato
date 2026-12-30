package main

import (
	"io"
	"net"
	"strconv"
	"strings"
	"testing"
	"time"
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
