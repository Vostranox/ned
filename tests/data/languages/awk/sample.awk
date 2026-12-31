# sample.awk
BEGIN { FS = ":" }
$3 > 1000 {
    count[$1]++
    printf "%s has %d\n", $1, count[$1]
}
END { print "done" }
