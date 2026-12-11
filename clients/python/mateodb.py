"""Minimal MateoDB client for Python (standard library only).

Example:
    client = Client("127.0.0.1:7700", token="secret")
    client.put("users", "1", {"name": "Mateo"})
    print(client.get("users", "1"))
"""

import json
import urllib.parse
import urllib.request


class MateoDBError(Exception):
    pass


class Client:
    def __init__(self, addr="127.0.0.1:7700", token=None):
        self.base = f"http://{addr}"
        self.token = token

    def _request(self, method, path, body=None):
        data = None if body is None else json.dumps(body).encode()
        request = urllib.request.Request(self.base + path, data=data, method=method)
        if body is not None:
            request.add_header("Content-Type", "application/json")
        if self.token:
            request.add_header("Authorization", f"Bearer {self.token}")
        try:
            with urllib.request.urlopen(request) as response:
                return json.loads(response.read() or b"null")
        except urllib.error.HTTPError as error:
            message = error.read().decode(errors="replace")
            raise MateoDBError(f"{error.code}: {message}") from error

    def health(self):
        return self._request("GET", "/health")

    def put(self, collection, key, value):
        return self._request("PUT", f"/v1/{_seg(collection)}/{_seg(key)}", value)

    def get(self, collection, key):
        return self._request("GET", f"/v1/{_seg(collection)}/{_seg(key)}")

    def delete(self, collection, key):
        return self._request("DELETE", f"/v1/{_seg(collection)}/{_seg(key)}")

    def keys(self, collection):
        return self._request("GET", f"/v1/{_seg(collection)}")

    def sql(self, query):
        return self._request("POST", "/v1/sql", {"query": query})


def _seg(value):
    return urllib.parse.quote(str(value), safe="")
