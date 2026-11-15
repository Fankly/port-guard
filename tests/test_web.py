"""Regression checks for the combined browser/API development entry point."""
import errno
import importlib.util
from pathlib import Path
import unittest
from unittest.mock import MagicMock, patch


ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location('port_guard_web', ROOT / 'tools/web.py')
web = importlib.util.module_from_spec(spec)
spec.loader.exec_module(web)


class WebStartupTests(unittest.TestCase):
    def test_dev_starts_backend_before_ui_and_cleans_up(self):
        order = []
        worker = MagicMock()
        server = MagicMock()
        vite = MagicMock()
        vite.returncode = 0
        vite.poll.return_value = 0

        def backend(_database):
            order.append('backend')
            return worker

        def bind_http(*_args, **_kwargs):
            order.append('bind-api')
            return server

        def check_ui(_port):
            order.append('check-ui')

        def start_ui(*_args, **_kwargs):
            order.append('ui')
            return vite

        with patch.object(web.sys, 'argv', ['web.py', '--dev', '--database', '/tmp/port-guard-startup-test.sqlite3']), \
                patch.object(web, 'Worker', side_effect=backend), \
                patch.object(web, 'ThreadingHTTPServer', side_effect=bind_http) as http, \
                patch.object(web, 'check_ui_port', side_effect=check_ui) as ui_check, \
                patch.object(web.shutil, 'which', return_value='/usr/bin/npm'), \
                patch.object(web.subprocess, 'Popen', side_effect=start_ui) as popen, \
                patch.object(web.threading, 'Thread') as thread:
            web.main()
            self.assertEqual(order, ['bind-api', 'check-ui', 'backend', 'ui'])
            self.assertEqual(http.call_args.args[0], ('127.0.0.1', 1421))
            ui_check.assert_called_once_with(1420)
            self.assertTrue(server.api_only)
            self.assertEqual(popen.call_args.args[0][-5:], ['run', 'dev:ui', '--', '--port', '1420'])
            self.assertEqual(popen.call_args.kwargs['env']['PORT_GUARD_API_PORT'], '1421')
            thread.call_args.kwargs['target']()
            server.shutdown.assert_called_once()
            server.server_close.assert_called_once()
            worker.close.assert_called_once()

    def test_ui_failure_exits_with_error_and_closes_backend(self):
        worker = MagicMock()
        vite = MagicMock()
        vite.poll.return_value = 1
        vite.returncode = 1
        with patch.object(web.sys, 'argv', ['web.py', '--dev']), \
                patch.object(web, 'Worker', return_value=worker), \
                patch.object(web, 'ThreadingHTTPServer', return_value=MagicMock()), \
                patch.object(web, 'check_ui_port'), \
                patch.object(web.shutil, 'which', return_value='/usr/bin/npm'), \
                patch.object(web.subprocess, 'Popen', return_value=vite), \
                patch.object(web.threading, 'Thread'):
            with self.assertRaises(SystemExit) as error:
                web.main()
            self.assertEqual(error.exception.code, 1)
            worker.close.assert_called_once()

    def test_busy_api_exits_before_starting_backend_or_ui(self):
        with patch.object(web.sys, 'argv', ['web.py', '--dev']), \
                patch.object(web, 'ThreadingHTTPServer', side_effect=OSError(errno.EADDRINUSE, 'Address already in use')), \
                patch.object(web, 'Worker') as worker, \
                patch.object(web, 'check_ui_port') as ui_check, \
                patch.object(web.shutil, 'which', return_value='/usr/bin/npm'), \
                patch.object(web.subprocess, 'Popen') as popen:
            with self.assertRaises(SystemExit) as error:
                web.main()
            self.assertIn('API port 1421', str(error.exception))
            self.assertIn('already in use', str(error.exception))
            self.assertIn('http://127.0.0.1:1420', str(error.exception))
            self.assertIn('--ui-port', str(error.exception))
            worker.assert_not_called()
            ui_check.assert_not_called()
            popen.assert_not_called()

    def test_busy_ui_releases_api_without_starting_backend(self):
        server = MagicMock()
        with patch.object(web.sys, 'argv', ['web.py', '--dev']), \
                patch.object(web, 'ThreadingHTTPServer', return_value=server), \
                patch.object(web, 'check_ui_port', side_effect=OSError(errno.EADDRINUSE, 'Address already in use')), \
                patch.object(web, 'Worker') as worker, \
                patch.object(web.shutil, 'which', return_value='/usr/bin/npm'), \
                patch.object(web.subprocess, 'Popen') as popen:
            with self.assertRaises(SystemExit) as error:
                web.main()
            self.assertIn('UI port 1420', str(error.exception))
            server.server_close.assert_called_once()
            worker.assert_not_called()
            popen.assert_not_called()

    def test_custom_ports_update_proxy_and_trusted_origins(self):
        server = MagicMock()
        vite = MagicMock()
        vite.returncode = 0
        vite.poll.return_value = 0
        with patch.object(web.sys, 'argv', ['web.py', '--dev', '--port', '1423', '--ui-port', '1424']), \
                patch.object(web, 'ThreadingHTTPServer', return_value=server) as http, \
                patch.object(web, 'check_ui_port') as ui_check, \
                patch.object(web, 'Worker', return_value=MagicMock()), \
                patch.object(web.shutil, 'which', return_value='/usr/bin/npm'), \
                patch.object(web.subprocess, 'Popen', return_value=vite) as popen, \
                patch.object(web.threading, 'Thread'):
            web.main()
            self.assertEqual(http.call_args.args[0], ('127.0.0.1', 1423))
            ui_check.assert_called_once_with(1424)
            self.assertEqual(popen.call_args.args[0][-3:], ['--', '--port', '1424'])
            self.assertEqual(popen.call_args.kwargs['env']['PORT_GUARD_API_PORT'], '1423')
            self.assertEqual(server.allowed_hosts, {'localhost:1423', '127.0.0.1:1423'})
            self.assertEqual(server.allowed_origins, {
                'http://localhost:1423', 'http://127.0.0.1:1423',
                'http://localhost:1424', 'http://127.0.0.1:1424',
            })

    def test_backend_startup_failure_releases_api(self):
        server = MagicMock()
        with patch.object(web.sys, 'argv', ['web.py', '--api-only']), \
                patch.object(web, 'ThreadingHTTPServer', return_value=server), \
                patch.object(web, 'Worker', side_effect=RuntimeError('Rust startup failed')):
            with self.assertRaisesRegex(RuntimeError, 'Rust startup failed'):
                web.main()
            server.server_close.assert_called_once()

    def test_invalid_ports_exit_before_binding(self):
        for args in (
            ['--dev', '--port', '0'], ['--dev', '--port', '65536'],
            ['--dev', '--ui-port', '-1'], ['--dev', '--ui-port', '65536'],
            ['--dev', '--port', '1420'], ['--api-only', '--ui-port', '1424'],
        ):
            with self.subTest(args=args), \
                    patch.object(web.sys, 'argv', ['web.py', *args]), \
                    patch.object(web.sys, 'stderr'), \
                    patch.object(web, 'ThreadingHTTPServer') as http, \
                    patch.object(web, 'Worker') as worker:
                with self.assertRaises(SystemExit) as error:
                    web.main()
                self.assertEqual(error.exception.code, 2)
                http.assert_not_called()
                worker.assert_not_called()


if __name__ == '__main__':
    unittest.main()
