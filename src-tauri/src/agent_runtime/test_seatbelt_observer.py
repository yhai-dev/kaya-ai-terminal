import unittest

from seatbelt_policy import sandbox_profile


class ObserverSocketPolicyTest(unittest.TestCase):
    def test_default_has_no_uds_exception(self):
        self.assertNotIn('remote unix-socket', sandbox_profile('/tmp/run', [], [12345]))

    def test_exact_socket_changes_only_one_rule(self):
        base = sandbox_profile('/tmp/run', [], [12345])
        path = '/private/tmp/kaya-observer-501-0123456789abcdef/collector.sock'
        rule = '(allow network-outbound (remote unix-socket (path-literal "' + path + '")))'
        actual = sandbox_profile('/tmp/run', [], [12345], path)
        self.assertEqual(actual.count(rule), 1)
        self.assertEqual(actual.replace('\n' + rule, ''), base)

    def test_path_escaping_is_rejected(self):
        for bad in ('"', '\\', '\n', '\r', '\0'):
            with self.subTest(bad=repr(bad)), self.assertRaises(ValueError):
                sandbox_profile('/tmp/run', [], [12345], '/tmp/' + bad + 'x')


if __name__ == '__main__':
    unittest.main()
