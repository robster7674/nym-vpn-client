import unittest

from perfrun.symbols import CAP, LIMIT, shorten

LONG = "hyper::proto::h2::server::H2Stream<hyper_util::service::glue::TowerToHyperServiceFuture<tower::util::MapRequest<" + "x" * LIMIT + ">>, tonic::body::Body>"


class ShortenTest(unittest.TestCase):
    def test_short_text_is_left_alone(self):
        name = "<nym_vpn_lib::tunnel::Tunnel<alloc::vec::Vec<u8>> as core::future::Future>::poll"
        self.assertEqual(shorten(name), name)

    def test_nested_arguments_are_elided_and_the_outer_ones_kept(self):
        self.assertEqual(shorten(f"spawn<{LONG}>"), "spawn<hyper::proto::h2::server::H2Stream<…>>")
        self.assertEqual(
            shorten(f"<nym_vpnd::service::Listener<{LONG}> as core::future::Future>::poll"),
            "<nym_vpnd::service::Listener<…> as core::future::Future>::poll",
        )

    def test_each_nested_group_is_elided_once(self):
        self.assertEqual(shorten(f"map<a::B<{LONG}>, c::D<{LONG}>, e::F>"), "map<a::B<…>, c::D<…>, e::F>")

    def test_arrow_is_not_a_bracket(self):
        self.assertEqual(shorten(f"call<fn(u8) -> a::B<{LONG}>, c::D>::run"), "call<fn(u8) -> a::B<…>, c::D>::run")

    def test_whole_script_line_keeps_address_offset_and_binary(self):
        line = f"\t    64c1e42a3c66 new_task<{LONG}>+0x4656 (inlined)"
        self.assertEqual(shorten(line), "\t    64c1e42a3c66 new_task<hyper::proto::h2::server::H2Stream<…>>+0x4656 (inlined)")

    def test_what_is_still_long_is_capped_with_its_end_kept(self):
        short = shorten("\t    64c1e42a3c66 " + "a::" * 300 + "poll+0x10 (/opt/bin/nym-vpnd)")
        self.assertEqual(len(short), CAP)
        self.assertTrue(short.startswith("\t    64c1e42a3c66 a::a::"))
        self.assertTrue(short.endswith("poll+0x10 (/opt/bin/nym-vpnd)"))
        self.assertIn("…", short)

    def test_unpaired_brackets_do_not_swallow_the_end_of_the_line(self):
        self.assertTrue(shorten("a>b>" + "c" * LIMIT + "<d<e").startswith("a>b>ccc"))
        line = "\t    64c1e42a3c66 std::operator<<" + "x" * LIMIT + "+0x10 (/usr/lib/libstdc++.so.6)"
        self.assertEqual(shorten(line), line)
        capped = shorten("\t    64c1e42a3c66 std::operator<<" + "x" * 2 * CAP + "+0x10 (/usr/lib/libstdc++.so.6)")
        self.assertEqual(len(capped), CAP)
        self.assertTrue(capped.endswith("+0x10 (/usr/lib/libstdc++.so.6)"))


if __name__ == "__main__":
    unittest.main()
