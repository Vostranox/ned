// sample.cpp -- language-layer probe (C++, bsd style)
#include <vector>
#include <string>
#include <map>

namespace ned
{
namespace detail
{

template <typename T, int N = 4>
class Buffer
{
public:
    Buffer() = default;
    explicit Buffer(std::size_t n) : data_(n), size_(n) {}

    T &operator[](std::size_t i) { return data_[i]; }
    std::size_t size() const noexcept
    {
        return size_;
    }

private:
    std::vector<T> data_;
    std::size_t size_ = 0;
};

struct Point
{
    double x = 0.0;
    double y = 0.0;
};

} // namespace detail

std::map<std::string, std::vector<int>> index_words(const std::vector<std::string> &words)
{
    std::map<std::string, std::vector<int>> out;
    int i = 0;
    for (const auto &w : words)
    {
        out[w].push_back(i++);
    }
    auto lambda = [&out](int k) -> bool
    {
        return out.size() > static_cast<std::size_t>(k);
    };
    if (lambda(3))
    {
        out.clear();
    }
    return out;
}

} // namespace ned

int main()
{
    ned::detail::Buffer<int> buf(8);
    std::vector<std::pair<int, std::string>> pairs = {{1, "one"}, {2, "two"}};
    const char *raw = R"(raw "string" with (parens))";
    return buf.size() > 0 ? 0 : 1;
}
