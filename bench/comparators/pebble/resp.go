package main

import (
	"bufio"
	"errors"
	"io"
	"log"
	"net"
	"strconv"
	"strings"

	"github.com/cockroachdb/pebble/v2"
)

// The limits of estrato: 1 KiB keys, 1 MiB values, 4096 keys in one DEL.
const (
	maxKey  = 1 << 10
	maxBulk = 1 << 20
	maxArgs = 4097
	// A pipeline is committed and answered at least this often.
	maxBatch = 4 << 20
	maxOut   = 1 << 20
)

var errProtocol = errors.New("protocol error")

func (s *store) serve(listener net.Listener) error {
	for {
		conn, err := listener.Accept()
		if err != nil {
			return err
		}
		go func() {
			defer conn.Close()
			err := s.handle(conn)
			if err != nil && !errors.Is(err, io.EOF) && !errors.Is(err, net.ErrClosed) {
				log.Printf("connection: %v", err)
			}
		}()
	}
}

type session struct {
	store   *store
	batch   *pebble.Batch
	pending map[string]struct{}
	// Replies not sent yet: they wait for the batch.
	out []byte
}

func (s *store) handle(conn net.Conn) error {
	in := bufio.NewReaderSize(conn, 64<<10)
	c := &session{store: s, batch: s.db.NewBatch(), pending: map[string]struct{}{}}
	defer func() { _ = c.batch.Close() }()
	for {
		args, err := readCommand(in)
		if err != nil {
			return err
		}
		if len(args) > 0 {
			if err := c.execute(args); err != nil {
				return err
			}
		}
		if in.Buffered() == 0 || c.batch.Len() > maxBatch || len(c.out) > maxOut {
			if err := c.commit(); err != nil {
				return err
			}
			if len(c.out) > 0 {
				if _, err := conn.Write(c.out); err != nil {
					return err
				}
				c.out = c.out[:0]
			}
		}
	}
}

func (c *session) commit() error {
	if c.batch.Empty() {
		return nil
	}
	if err := c.batch.Commit(c.store.sync); err != nil {
		return err
	}
	// A committed batch is not reused: the database may still hold it.
	if err := c.batch.Close(); err != nil {
		return err
	}
	c.batch = c.store.db.NewBatch()
	clear(c.pending)
	return nil
}

func (c *session) execute(args [][]byte) error {
	switch name := strings.ToUpper(string(args[0])); {
	case name == "PING" && len(args) == 1:
		c.out = append(c.out, "+PONG\r\n"...)
	case name == "PING" && len(args) == 2:
		c.bulk(args[1])
	case name == "GET" && len(args) == 2 && len(args[1]) <= maxKey:
		if _, ok := c.pending[string(args[1])]; ok {
			if err := c.commit(); err != nil {
				return err
			}
		}
		value, closer, err := c.store.db.Get(args[1])
		if errors.Is(err, pebble.ErrNotFound) {
			c.out = append(c.out, "$-1\r\n"...)
			return nil
		}
		if err != nil {
			return err
		}
		c.bulk(value)
		return closer.Close()
	case name == "SET" && len(args) == 3 && len(args[1]) <= maxKey:
		if err := c.batch.Set(args[1], args[2], nil); err != nil {
			return err
		}
		c.pending[string(args[1])] = struct{}{}
		c.out = append(c.out, "+OK\r\n"...)
	case name == "DEL" && len(args) >= 2:
		return c.del(args[1:])
	default:
		c.out = append(c.out, "-ERR unknown command or wrong arguments\r\n"...)
	}
	return nil
}

// del answers how many keys existed, so earlier writes are committed first.
func (c *session) del(keys [][]byte) error {
	if err := c.commit(); err != nil {
		return err
	}
	removed := 0
	for _, key := range keys {
		if _, ok := c.pending[string(key)]; ok {
			continue
		}
		_, closer, err := c.store.db.Get(key)
		if errors.Is(err, pebble.ErrNotFound) {
			continue
		}
		if err != nil {
			return err
		}
		if err := closer.Close(); err != nil {
			return err
		}
		if err := c.batch.Delete(key, nil); err != nil {
			return err
		}
		c.pending[string(key)] = struct{}{}
		removed++
	}
	c.out = append(c.out, ':')
	c.out = strconv.AppendInt(c.out, int64(removed), 10)
	c.out = append(c.out, "\r\n"...)
	return nil
}

func (c *session) bulk(value []byte) {
	c.out = append(c.out, '$')
	c.out = strconv.AppendInt(c.out, int64(len(value)), 10)
	c.out = append(c.out, "\r\n"...)
	c.out = append(c.out, value...)
	c.out = append(c.out, "\r\n"...)
}

// readCommand reads one array of bulk strings, or an inline command.
func readCommand(in *bufio.Reader) ([][]byte, error) {
	line, err := readLine(in)
	if err != nil {
		return nil, err
	}
	if len(line) == 0 || line[0] != '*' {
		return fields(line), nil
	}
	count, err := strconv.Atoi(string(line[1:]))
	if err != nil || count < 0 || count > maxArgs {
		return nil, errProtocol
	}
	args := make([][]byte, count)
	for i := range args {
		header, err := readLine(in)
		if err != nil {
			return nil, err
		}
		if len(header) == 0 || header[0] != '$' {
			return nil, errProtocol
		}
		length, err := strconv.Atoi(string(header[1:]))
		if err != nil || length < 0 || length > maxBulk {
			return nil, errProtocol
		}
		data := make([]byte, length+2)
		if _, err := io.ReadFull(in, data); err != nil {
			return nil, err
		}
		if data[length] != '\r' || data[length+1] != '\n' {
			return nil, errProtocol
		}
		args[i] = data[:length]
	}
	return args, nil
}

// readLine returns the next line without its ending. It is only valid until the
// next read.
func readLine(in *bufio.Reader) ([]byte, error) {
	line, err := in.ReadSlice('\n')
	if err != nil {
		return nil, err
	}
	line = line[:len(line)-1]
	if len(line) > 0 && line[len(line)-1] == '\r' {
		line = line[:len(line)-1]
	}
	return line, nil
}

func fields(line []byte) [][]byte {
	var args [][]byte
	for _, f := range strings.Fields(string(line)) {
		args = append(args, []byte(f))
	}
	return args
}
