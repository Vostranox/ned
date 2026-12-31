# sample.rb
module Sample
  class Greeter
    def initialize(name)
      @name = name
    end

    def greet(loud: false)
      greeting = "Hello, #{@name}"
      loud ? greeting.upcase : greeting
    end
  end
end
