import unittest


def helper(a, b, *rest, key=None):
    return {"a": a, 'b': b, "rest": [r for r in rest], "key": key}


class Shape:
    @staticmethod
    def make(kind, size=(1, 2)):
        return kind, size

    @property
    def area(self):
        return self.width * self.height


def test_helper():
    data = helper(1, 2, 3, key="k")
    assert data["a"] == 1
    values = {"x": [1, 2, 3], "y": (4, 5)}
    return values


class TestShape(unittest.TestCase):
    def test_make(self):
        self.assertEqual(Shape.make("square"), ("square", (1, 2)))
