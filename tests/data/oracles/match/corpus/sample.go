// Package probe is a language-layer probe for ned.
package probe

import (
	"fmt"
	"strings"
)

// Pane is a workspace pane.
type Pane struct {
	ID   int
	Name string
	Tags []string
}

type Shape interface {
	Area() float64
}

const (
	maxPanes = 16
	label    = "pane"
)

func NewPane(id int, name string) *Pane {
	return &Pane{
		ID:   id,
		Name: name,
	}
}

func (p *Pane) Label() string {
	if p == nil {
		return ""
	} else if p.ID > maxPanes {
		return fmt.Sprintf("%s-%d", label, p.ID)
	}
	return strings.ToUpper(p.Name)
}

func classify(n int) string {
	switch {
	case n < 0:
		return "negative"
	case n == 0:
		return "zero"
	default:
		return "positive"
	}
}

func worker(jobs <-chan int, results chan<- string) {
	for j := range jobs {
		select {
		case results <- classify(j):
		default:
			fmt.Println("dropped",
				j)
		}
	}
	go func() {
		defer close(results)
	}()
}

var raw = `raw string with "quotes" and (parens)`
var r = 'x'
