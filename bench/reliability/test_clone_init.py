import importlib.util
from pathlib import Path
from types import SimpleNamespace
import unittest
from unittest.mock import MagicMock, call, patch


spec = importlib.util.spec_from_file_location('clone_init', Path(__file__).with_name('clone-init.py'))
clone_init = importlib.util.module_from_spec(spec)
spec.loader.exec_module(clone_init)


class CloneInitTests(unittest.TestCase):
    def test_moves_only_the_hook_and_worker_before_starting_the_clone_test(self):
        root = MagicMock()
        members = MagicMock()
        members.read_text.side_effect = ['14\n15\n', '']
        leaf = MagicMock()
        root.__truediv__.side_effect = {'cgroup.procs': members, 'driver': leaf}.__getitem__
        leaf_members = leaf.__truediv__.return_value

        def command(*argv, **kwargs):
            if argv[0] == str(clone_init.TEST):
                self.assertEqual(leaf_members.write_text.call_args_list, [call('14'), call('15')])
                self.assertEqual(members.read_text.call_count, 2)

        with (patch.object(clone_init, 'CGROUP', root), patch.object(clone_init, 'run', side_effect=command) as run,
              patch.object(clone_init.os, 'getpid', return_value=15),
              patch.object(clone_init.os, 'getppid', return_value=14),
              patch.object(clone_init.os, 'geteuid', return_value=0),
              patch.object(clone_init.os, 'stat', side_effect=[SimpleNamespace(st_ino=1), SimpleNamespace(st_ino=2)])):
            clone_init.run_isolated(Path('/fixture'), False)
        self.assertEqual(run.call_args_list[-1].args[0], str(clone_init.TEST))
        leaf.mkdir.assert_called_once_with()

    def test_refuses_to_move_any_unrelated_process(self):
        root = MagicMock()
        root.__truediv__.return_value.read_text.return_value = '14\n15\n16\n'
        with (patch.object(clone_init.os, 'getpid', return_value=15),
              patch.object(clone_init.os, 'getppid', return_value=14), self.assertRaisesRegex(RuntimeError, 'unrelated')):
            clone_init.enter_leaf(root)
        self.assertEqual(root.__truediv__.call_args_list, [call('cgroup.procs')])
