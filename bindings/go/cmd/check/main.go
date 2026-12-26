//go:build darwin || linux

// Command check compares concurrent renders with precomputed CLI output.
package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"

	fw "github.com/CodedByYou/foliwarp/bindings/go"
)

func must(err error) {
	if err != nil {
		panic(err)
	}
}
func read(path string) []byte { b, err := os.ReadFile(path); must(err); return b }
func number(v string) int {
	i, err := strconv.Atoi(v)
	must(err)
	if i < 1 {
		panic("expected positive value")
	}
	return i
}
func cpuMs() float64 {
	var u syscall.Rusage
	must(syscall.Getrusage(syscall.RUSAGE_SELF, &u))
	return float64(u.Utime.Nano()+u.Stime.Nano()) / 1e6
}

func main() {
	a := os.Args[1:]
	if len(a) < 3 {
		panic("pass one INPUT OUTPUT [fonts...] or check DIRECTORY WORKERS ROUNDS [fonts...]")
	}
	if a[0] == "one" {
		r, err := fw.New(a[3:]...)
		must(err)
		defer r.Close()
		pdf, err := r.Render(string(read(a[1])))
		must(err)
		f, err := os.OpenFile(a[2], os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0644)
		must(err)
		_, err = f.Write(pdf)
		must(err)
		must(f.Close())
		return
	}
	if len(a) < 4 || a[0] != "check" {
		panic("unknown command")
	}
	workers, rounds := number(a[2]), number(a[3])
	paths, err := filepath.Glob(filepath.Join(a[1], "*.html"))
	must(err)
	if len(paths) == 0 {
		panic("no fixtures")
	}
	var inputs []string
	var reference [][]byte
	for _, path := range paths {
		inputs = append(inputs, string(read(path)))
		reference = append(reference, read(strings.TrimSuffix(path, ".html")+".pdf"))
	}
	r, err := fw.New(a[4:]...)
	must(err)
	defer r.Close()
	check := func(i int) {
		n := i % len(inputs)
		pdf, err := r.Render(inputs[n])
		must(err)
		if !bytes.Equal(pdf, reference[n]) {
			panic(fmt.Sprintf("mismatch at input %d", n))
		}
	}
	var ready, done sync.WaitGroup
	ready.Add(workers)
	done.Add(workers)
	start := make(chan struct{})
	times := make([]float64, workers*rounds)
	for id := 0; id < workers; id++ {
		go func(id int) {
			defer done.Done()
			for i := 0; i < 8; i++ {
				check(id + i)
			}
			ready.Done()
			<-start
			for i := 0; i < rounds; i++ {
				t := time.Now()
				check(id + i)
				times[id*rounds+i] = float64(time.Since(t)) / 1e6
			}
		}(id)
	}
	ready.Wait()
	cpu := cpuMs()
	t := time.Now()
	close(start)
	done.Wait()
	elapsed := float64(time.Since(t)) / 1e6
	must(json.NewEncoder(os.Stdout).Encode(map[string]any{"elapsed": elapsed, "cpu": cpuMs() - cpu, "times": times}))
}
