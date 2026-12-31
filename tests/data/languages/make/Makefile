# A sample makefile.
CC ?= cc
CFLAGS := -O2 -Wall
OBJS = main.o util.o

all: app

app: $(OBJS)
	$(CC) $(CFLAGS) -o $@ $^

.PHONY: clean
clean:
	rm -f app $(OBJS)
