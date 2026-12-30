// Command pebble-resp is the Go comparator of the benchmark suite: a thin RESP2
// server over Pebble that does what estrato does with the same commands. Writes
// that arrive pipelined on a connection are committed as one batch, concurrent
// commits share an fsync (Pebble's own group commit), a GET of a key with a
// write pending waits for it, and no reply leaves before the writes of earlier
// commands are committed.
package main

import (
	"flag"
	"log"
	"net"
	"time"

	"github.com/cockroachdb/pebble/v2"
	"github.com/cockroachdb/pebble/v2/bloom"
	"github.com/cockroachdb/pebble/v2/sstable"
)

type config struct {
	dir           string
	fsync         string
	fsyncInterval time.Duration
	memtableMB    int
	cacheMB       int
	blockKB       int
	bloomBits     int
}

type store struct {
	db   *pebble.DB
	sync *pebble.WriteOptions
	stop chan struct{}
}

type quiet struct{}

func (quiet) Infof(string, ...any)           {}
func (quiet) Errorf(format string, a ...any) { log.Printf(format, a...) }
func (quiet) Fatalf(format string, a ...any) { log.Fatalf(format, a...) }

func open(c config) (*store, error) {
	opts := &pebble.Options{
		CacheSize:    int64(c.cacheMB) << 20,
		MemTableSize: uint64(c.memtableMB) << 20,
		// The active memtable and one being flushed, as in estrato.
		MemTableStopWritesThreshold: 2,
		Logger:                      quiet{},
	}
	for i := range opts.Levels {
		level := &opts.Levels[i]
		level.BlockSize = c.blockKB << 10
		// estrato does not compress blocks.
		level.Compression = func() *sstable.CompressionProfile { return sstable.NoCompression }
		if c.bloomBits > 0 {
			level.FilterPolicy = bloom.FilterPolicy(c.bloomBits)
		}
	}
	db, err := pebble.Open(c.dir, opts)
	if err != nil {
		return nil, err
	}
	s := &store{db: db, sync: pebble.Sync, stop: make(chan struct{})}
	if c.fsync == "interval" {
		s.sync = pebble.NoSync
		go s.syncEvery(c.fsyncInterval)
	}
	return s, nil
}

// syncEvery makes the log durable on a timer: an empty record with Sync.
func (s *store) syncEvery(interval time.Duration) {
	ticker := time.NewTicker(interval)
	defer ticker.Stop()
	for {
		select {
		case <-s.stop:
			return
		case <-ticker.C:
			if err := s.db.LogData(nil, pebble.Sync); err != nil {
				log.Fatalf("fsync: %v", err)
			}
		}
	}
}

func (s *store) close() error {
	close(s.stop)
	return s.db.Close()
}

func main() {
	var c config
	addr := flag.String("addr", "127.0.0.1:6379", "address to listen on")
	flag.StringVar(&c.dir, "dir", "data", "data directory")
	flag.StringVar(&c.fsync, "fsync", "always", "always or interval")
	flag.DurationVar(&c.fsyncInterval, "fsync-interval", 100*time.Millisecond, "period of interval")
	flag.IntVar(&c.memtableMB, "memtable-mb", 32, "size of each memtable")
	flag.IntVar(&c.cacheMB, "cache-mb", 64, "block cache")
	flag.IntVar(&c.blockKB, "block-kb", 4, "block size")
	flag.IntVar(&c.bloomBits, "bloom-bits", 10, "bloom filter bits per key, 0 for none")
	flag.Parse()
	if c.fsync != "always" && c.fsync != "interval" {
		log.Fatalf("unknown -fsync %q", c.fsync)
	}

	s, err := open(c)
	if err != nil {
		log.Fatalf("opening %s: %v", c.dir, err)
	}
	listener, err := net.Listen("tcp", *addr)
	if err != nil {
		log.Fatal(err)
	}
	log.Printf("pebble-resp: listening on %s", *addr)
	// Stopped by a signal; recovery is the log's job, as for the other servers.
	log.Fatal(s.serve(listener))
}
