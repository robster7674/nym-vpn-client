import unittest

from perfrun.offcpu import fold_offcpu, format_folded

# perf script -F comm,pid,tid,cpu,time,event,trace,ip,sym of a system-wide sched_switch recording.
SCRIPT = """\
nym-vpnd   100/101   [000]  10.000000: sched:sched_switch: prev_comm=nym-vpnd prev_pid=101 prev_prio=120 prev_state=S ==> next_comm=swapper/0 next_pid=0 next_prio=120
\tffffffff81000001 __schedule
\tffffffff81000002 schedule
\t    55550000aaaa tokio::runtime::park::Inner::park
\t    55550000bbbb nym_vpn_lib::connect

swapper     0/0     [001]  10.250000: sched:sched_switch: prev_comm=swapper/1 prev_pid=0 prev_prio=120 prev_state=R ==> next_comm=nym-vpnd next_pid=101 next_prio=120
\tffffffff81000001 __schedule

other     7/7     [002]  10.300000: sched:sched_switch: prev_comm=other prev_pid=7 prev_prio=120 prev_state=S ==> next_comm=swapper/2 next_pid=0 next_prio=120
\tffffffff81000001 __schedule

nym-vpnd   100/102   [000]  11.000000: sched:sched_switch: prev_comm=tokio-rt prev_pid=102 prev_prio=120 prev_state=D ==> next_comm=swapper/0 next_pid=0 next_prio=120
\tffffffff81000001 __schedule
\t    55550000cccc a;b

swapper     0/0     [000]  11.000500: sched:sched_switch: prev_comm=swapper/0 prev_pid=0 prev_prio=120 prev_state=R ==> next_comm=tokio-rt next_pid=102 next_prio=120

nym-vpnd   100/101   [000]  12.000000: sched:sched_switch: prev_comm=nym-vpnd prev_pid=101 prev_prio=120 prev_state=S ==> next_comm=swapper/0 next_pid=0 next_prio=120
\tffffffff81000001 __schedule
"""


class OffCpuTest(unittest.TestCase):
    def test_charges_wait_to_switch_out_stack(self):
        folded = fold_offcpu(SCRIPT, pid=100)
        self.assertEqual(folded, {
            "nym-vpnd;nym_vpn_lib::connect;tokio::runtime::park::Inner::park;schedule;__schedule;[wait:S]": 250000,
            "nym-vpnd;a:b;__schedule;[wait:D]": 500,
        })

    def test_ignores_other_processes_and_open_waits(self):
        self.assertEqual(fold_offcpu(SCRIPT, pid=7), {})

    def test_compact_field_form(self):
        script = (
            "python3 900/901 [007] 5.000000: sched:sched_switch: python3:901 [120] S ==> swapper/7:0 [120]\n"
            "\tffffffffb86a97c0 do_nanosleep\n\n"
            "kworker/6:0 55/55 [006] 5.050000: sched:sched_switch: kworker/6:0:55 [120] R ==> python3:901 [120]\n"
        )
        self.assertEqual(fold_offcpu(script, pid=900), {"python3;do_nanosleep;[wait:S]": 50000})

    def test_lines_as_they_stream(self):
        self.assertEqual(fold_offcpu(iter(SCRIPT.splitlines(keepends=True)), pid=100), fold_offcpu(SCRIPT, pid=100))

    def test_long_frame_names_are_shortened(self):
        generic = "tokio::park<a::B<" + "x" * 5000 + ">>"
        script = (
            "nym-vpnd 1/1 [000] 10.000000: sched:sched_switch: nym-vpnd:1 [120] S ==> swapper:0 [120]\n"
            f"\tffff0001 {generic}\n\n"
            "swapper 0/0 [000] 10.250000: sched:sched_switch: swapper:0 [120] R ==> nym-vpnd:1 [120]\n"
        )
        self.assertEqual(fold_offcpu(script, 1), {"nym-vpnd;tokio::park<a::B<…>>;[wait:S]": 250000})

    def test_format(self):
        self.assertEqual(format_folded({"a;b": 3, "c": 0}), "a;b 3\n")


if __name__ == "__main__":
    unittest.main()
