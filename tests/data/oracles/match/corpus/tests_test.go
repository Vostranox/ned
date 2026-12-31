package shapes

import "testing"

type Point struct {
	X, Y int
	Tag  string
}

type Shape interface {
	Area() float64
	Name() string
}

func area(w, h int) int {
	return w * h
}

func TestArea(t *testing.T) {
	cases := []struct{ w, h, want int }{{1, 2, 2}, {3, 4, 12}}
	for _, c := range cases {
		if got := area(c.w, c.h); got != c.want {
			t.Errorf("area(%d, %d) = %d", c.w, c.h, got)
		}
	}
}

func BenchmarkArea(b *testing.B) {
	f := func(x int) int { return x * 2 }
	for i := 0; i < b.N; i++ {
		_ = f(area(i, i))
	}
}
