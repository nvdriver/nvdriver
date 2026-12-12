# SPDX-License-Identifier: MIT
import unittest
from run import analyse, percentile, FIELDS
HEADER = ",".join(FIELDS)+"\n"
RAW = HEADER+"0,0,100,50,2,5,1\n0,1,100,50,2,15,1\n1,0,300,90,3,20,1\n1,1,300,90,3,30,1\n"


class Tests(unittest.TestCase):
    def test_complete(self):
        s=analyse(RAW,2,2)
        self.assertEqual(s["completion_interval_ns"],{"p50":15,"p95":30,"p99":30})
        self.assertEqual(s["median_process_cpu_ns"],70)
        self.assertEqual(s["voluntary_context_switches_total"],5)
        self.assertIsNone(s["true_wakeups"])

    def test_missing(self):
        with self.assertRaises(ValueError): analyse(RAW,3,2)

    def test_duplicate(self):
        with self.assertRaises(ValueError): analyse(RAW+"0,0,100,50,2,5,1\n",2,2)

    def test_wrong_output(self):
        with self.assertRaises(ValueError): analyse(RAW.replace("5,1\n","5,0\n"),2,2)

    def test_nan(self):
        with self.assertRaises(ValueError): analyse(RAW.replace(",5,1\n",",nan,1\n"),2,2)

    def test_inconsistent_cpu(self):
        with self.assertRaises(ValueError): analyse(RAW.replace("0,1,100,50","0,1,100,60"),2,2)

    def test_percentile(self):
        self.assertEqual(percentile([100,1,2],.95),100)

    def test_bad_header(self):
        with self.assertRaises(ValueError): analyse("oops\n",1,1)
