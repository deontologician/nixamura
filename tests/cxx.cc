// C++ exceptions in a program linked into the kernel image: thrown through
// several frames with destructors on the way, caught by a base class,
// rethrown, and thrown by the C++ library's own code.
#include <cstdio>
#include <stdexcept>
#include <string>
#include <vector>

static int unwound;

struct Guard {
  ~Guard() { unwound++; }
};

[[gnu::noinline]] static int depth(int n) {
  Guard guard;
  if (n == 0)
    throw std::runtime_error("bottom");
  return depth(n - 1) + 1;
}

[[gnu::noinline]] static void again() {
  try {
    depth(2);
  } catch (const std::runtime_error &) {
    throw;
  }
}

int main() {
  try {
    depth(3);
    std::printf("cxx: no exception\n");
  } catch (const std::exception &e) {
    std::printf("cxx: caught %s past %d destructors\n", e.what(), unwound);
  }
  try {
    again();
  } catch (const std::logic_error &) {
    std::printf("cxx: wrong handler\n");
  } catch (const std::runtime_error &e) {
    std::printf("cxx: rethrown %s\n", e.what());
  }
  try {
    std::printf("cxx: %d\n", std::stoi(std::string("not a number")));
  } catch (const std::invalid_argument &) {
    std::printf("cxx: the library threw invalid_argument\n");
  }
  std::vector<int> v(3);
  try {
    std::printf("cxx: %d\n", v.at(unwound));
  } catch (const std::out_of_range &) {
    std::printf("cxx: out_of_range\n");
  }
  std::printf("cxx: done\n");
  return 0;
}
