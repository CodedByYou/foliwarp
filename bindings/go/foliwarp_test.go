package foliwarp

import (
	"bytes"
	"errors"
	"fmt"
	"sync"
	"testing"
)

func TestLifetime(t *testing.T) {
	if _, err := New("missing-font-for-test.ttf"); err == nil {
		t.Fatal("accepted missing font")
	}
	r, err := New()
	if err != nil {
		t.Fatal(err)
	}
	defer r.Close()
	for _, s := range []string{"", "\xff", "<img src=\"data:image/png;base64,?\">"} {
		if _, err = r.Render(s); err == nil {
			t.Fatal("accepted invalid input")
		}
	}
	copyOfRenderer := *r
	pdf, err := r.Render("<div style='height:20px;background:red'></div>")
	if err != nil || !bytes.HasPrefix(pdf, []byte("%PDF-")) {
		t.Fatal("render failed", err)
	}
	r.Close()
	if _, err = copyOfRenderer.Render("x"); !errors.Is(err, ErrClosed) {
		t.Fatal(err)
	}
}

func TestSimultaneousClose(t *testing.T) {
	r, err := New()
	if err != nil {
		t.Fatal(err)
	}
	start := make(chan struct{})
	var group sync.WaitGroup
	for i := 0; i < 12; i++ {
		group.Add(1)
		go func(i int) {
			defer group.Done()
			<-start
			_, err := r.Render(fmt.Sprintf("<div style='height:%dpx;background:blue'></div>", i+1))
			if err != nil && !errors.Is(err, ErrClosed) {
				t.Error(err)
			}
		}(i)
	}
	close(start)
	r.Close()
	group.Wait()
}
