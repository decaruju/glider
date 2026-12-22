#include "simdjson.h"
#include <chrono>
#include <cstring>
#include <memory>
#include <atomic>
#include <thread>
#include <vector>
using namespace simdjson;
using Clock = std::chrono::steady_clock;

struct Sum { uint64_t nodes, text, numbers; };
struct Sample { double parse, total; Sum sum; };

static void add(Sum &s, double d) { uint64_t b; std::memcpy(&b, &d, 8); s.numbers += b; }

static void walk(dom::element e, Sum &s) {
  s.nodes++;
  switch (e.type()) {
    case dom::element_type::ARRAY: for (auto c : dom::array(e)) walk(c, s); break;
    case dom::element_type::OBJECT:
      for (auto f : dom::object(e)) { s.text += f.key.size(); walk(f.value, s); } break;
    case dom::element_type::STRING: s.text += std::string_view(e).size(); break;
    case dom::element_type::INT64: add(s, double(int64_t(e))); break;
    case dom::element_type::UINT64: add(s, double(uint64_t(e))); break;
    case dom::element_type::DOUBLE: add(s, double(e)); break;
    default: break;
  }
}

static void walk(ondemand::value v, Sum &s) {
  s.nodes++;
  switch (ondemand::json_type(v.type())) {
    case ondemand::json_type::array: for (auto c : v.get_array()) walk(c.value(), s); break;
    case ondemand::json_type::object:
      for (auto f : v.get_object()) {
        s.text += std::string_view(f.unescaped_key()).size();
        walk(f.value().value(), s);
      } break;
    case ondemand::json_type::string: s.text += std::string_view(v.get_string()).size(); break;
    case ondemand::json_type::number: add(s, ondemand::number(v.get_number()).as_double()); break;
    case ondemand::json_type::boolean: (void)bool(v.get_bool()); break;
    default: (void)bool(v.is_null()); break;
  }
}

static double since(Clock::time_point t) { return std::chrono::duration<double>(Clock::now() - t).count(); }

// Lists the elements of long arrays near the root, which only skips over them,
// then shares them out in batches.
static void walk_parallel(dom::element e, Sum &s, unsigned threads, int depth = 0) {
  if (e.is_object() && depth < 2) {
    s.nodes++;
    for (auto f : dom::object(e)) { s.text += f.key.size(); walk_parallel(f.value, s, threads, depth + 1); }
    return;
  }
  if (!e.is_array() || depth >= 2) return walk(e, s);
  s.nodes++;
  std::vector<dom::element> items;
  for (auto c : dom::array(e)) items.push_back(c);
  size_t batch = items.size() / (threads * 4) + 1;
  std::atomic<size_t> next{0};
  std::vector<Sum> sums(threads, Sum{});
  auto work = [&](unsigned t) {
    Sum mine{};
    for (size_t from; (from = next.fetch_add(batch)) < items.size();)
      for (size_t i = from; i < std::min(from + batch, items.size()); i++) walk(items[i], mine);
    sums[t] = mine;
  };
  std::vector<std::thread> pool;
  if (items.size() > 1000) for (unsigned t = 1; t < threads; t++) pool.emplace_back(work, t);
  work(0);
  for (auto &t : pool) t.join();
  for (auto &p : sums) { s.nodes += p.nodes; s.text += p.text; s.numbers += p.numbers; }
}

// `buf` must have SIMDJSON_PADDING spare bytes. Returns false on any error.
extern "C" bool simdjson_dom(const uint8_t *buf, size_t len, bool reuse, unsigned readers, Sample *out) try {
  static dom::parser kept;
  out->sum = {};
  auto start = Clock::now();
  {
    std::unique_ptr<dom::parser> fresh;
    if (!reuse) fresh = std::make_unique<dom::parser>();
    dom::element root = (reuse ? kept : *fresh).parse(buf, len, false);
    out->parse = since(start);
    if (readers > 1) walk_parallel(root, out->sum, readers); else walk(root, out->sum);
  }
  out->total = since(start);
  return true;
} catch (const simdjson_error &) { return false; }

extern "C" bool simdjson_ondemand(const uint8_t *buf, size_t len, Sample *out) try {
  static ondemand::parser kept;
  out->sum = {};
  auto start = Clock::now();
  ondemand::document doc = kept.iterate(buf, len, len + SIMDJSON_PADDING);
  walk(ondemand::value(doc.get_value()), out->sum);
  if (!doc.at_end()) return false;
  out->total = since(start);
  out->parse = 0; // It has no separate parsing step.
  return true;
} catch (const simdjson_error &) { return false; }

// Times writing the document and freeing the text, after one run that is not timed.
extern "C" bool simdjson_write(const uint8_t *buf, size_t len, size_t runs, double *seconds,
                               void (*write)(const uint8_t *, size_t)) try {
  dom::parser parser;
  dom::element root = parser.parse(buf, len, false);
  {
    std::string first = simdjson::minify(root);
    write(reinterpret_cast<const uint8_t *>(first.data()), first.size());
  }
  for (size_t i = 0; i < runs; i++) {
    auto start = Clock::now();
    { std::string json = simdjson::minify(root); }
    seconds[i] = since(start);
  }
  return true;
} catch (const simdjson_error &) { return false; }

extern "C" size_t simdjson_padding() { return SIMDJSON_PADDING; }
extern "C" const char *simdjson_kernel() {
  static std::string name = get_active_implementation()->name();
  return name.c_str();
}
