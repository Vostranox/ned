# sample.fish
function greet --description 'Greet someone'
    set -l name $argv[1]
    if test -n "$name"
        echo "Hello, $name"
    end
end
