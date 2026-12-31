import unittest

from compare import regressions, uncovered


def form(*fields, **more):
    keys = ("title", "result", "by", "said")
    return {"system": "Greenhouse", "fields": [dict(zip(keys, field)) for field in fields], **more}


NAME = ("Name", "filled", "standard", "Ada")
DEGREE = ("Degree", "filled", "standard", "Master's Degree")


class Regressions(unittest.TestCase):
    def test_equal_fills_lose_nothing(self):
        self.assertEqual(regressions(form(NAME, DEGREE), form(NAME, DEGREE)), {})

    def test_an_answer_that_no_longer_goes_in_is_named(self):
        new = form(NAME, ("Degree", "failed", "", "no option"))
        self.assertEqual(regressions(form(NAME, DEGREE), new), {"Degree": "failed: no option"})
        self.assertEqual(regressions(form(NAME, DEGREE), form(NAME)), {"Degree": "no longer listed"})

    def test_a_second_try_does_not_hide_a_failed_first_one(self):
        for by in ("standard", "model"):
            new = form(NAME, ("Degree", "filled", by, "Master's Degree"), first_try_failures=[["Degree", "no option"]])
            self.assertEqual(regressions(form(NAME, DEGREE), new), {"Degree": "no option"})

    def test_an_answer_the_model_gives_now_counts_as_the_same_answer(self):
        saved, model = (form(("LinkedIn", "filled", by, "ada")) for by in ("standard", "model"))
        self.assertEqual(regressions(saved, model), {})
        self.assertEqual(regressions(model, form(("LinkedIn", "failed", "", "empty"))), {"LinkedIn": "failed: empty"})

    def test_a_question_only_the_new_version_lists_must_go_in_too(self):
        failed = ("Degree", "failed", "", "no option")
        self.assertEqual(regressions(form(NAME), form(NAME, failed)), {"Degree": "failed: no option"})
        self.assertEqual(regressions(form(NAME, failed), form(NAME, failed)), {})
        self.assertEqual(regressions(form(NAME), form(NAME, ("Why?", "left", "", "no rule"))), {})

    def test_a_form_that_no_longer_fills_is_a_loss_and_a_closed_one_is_not(self):
        self.assertEqual(regressions(form(NAME), {"error": "timed out"}), {"the whole form": "timed out"})
        self.assertEqual(regressions({"closed": True}, {"closed": True}), {})

    def test_equal_titles_are_told_apart(self):
        old = form(("School", "filled", "standard", "A"), ("School", "filled", "standard", "B"))
        new = form(("School", "filled", "standard", "A"), ("School", "left", "", "no rule"))
        self.assertEqual(regressions(old, new), {"School": "left: no rule"})

    def test_a_long_title_is_the_same_question_however_much_of_it_is_kept(self):
        words = "I agree " * 40
        old, new = (form((words[:most], "filled", "standard", "yes")) for most in (160, 300))
        self.assertEqual(regressions(old, new), {})

    def test_a_change_made_on_purpose_can_be_accepted(self):
        self.assertEqual(regressions(form(NAME, DEGREE), form(NAME), ["Degree"]), {})

    def test_too_few_forms_or_no_degree_is_no_pass(self):
        missing = uncovered([form(NAME, DEGREE)] * 3)
        self.assertIn("no Greenhouse form took School", missing)
        self.assertNotIn("no Greenhouse form took Degree", missing)
        self.assertIn("0 open Lever forms, needs 1", missing)


if __name__ == "__main__":
    unittest.main()
