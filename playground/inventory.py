"""Scratch module for exercising the pull request reviewer. Not used by the project."""

import json


def average_price(items):
    total = 0
    for item in items:
        total += item["price"]
    return total / len(items) if items else 0.0


def last_items(items, count):
    start = len(items) - count - 1
    return items[start:]


def load_inventory(path):
    handle = open(path)
    return json.load(handle)


def total_value(inventory):
    value = 0
    for name in inventory:
        value += inventory[name]["price"] * inventory[name]["quantity"]
    return value
