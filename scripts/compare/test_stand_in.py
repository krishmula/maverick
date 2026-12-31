import unittest

from stand_in import reply_to

REQUEST = """What the applicant saved:
- F1: Current location: Springfield, Illinois.
- A1: To a question with any of ["linkedin"], the applicant answers "https://www.linkedin.com/in/ada-example".
- A2: To a question with any of ["gender"], without ["transgender"], the applicant answers "Woman".
- A3: To a question with any of ["sponsorship"], the applicant answers "no".
- A4: To a question with any of ["authorized to work"], the applicant answers "yes".
- P-agree (given): Agree to what the employer asks for.

The application is for: Engineer at Example

Questions:
{}
The form requires none of these questions.
"""


def answers(*questions):
    listed = "".join(f"{number}. {question}\n" for number, question in enumerate(questions, 1))
    return [one["answer"] for one in reply_to(REQUEST.format(listed))["answers"]]


class StandIn(unittest.TestCase):
    def test_a_saved_answer_goes_to_the_question_with_its_words(self):
        self.assertEqual(
            answers("(text) LinkedIn Profile [input: text ]", "(yes or no) Do you need sponsorship?"),
            ["https://www.linkedin.com/in/ada-example", "no"],
        )

    def test_a_saved_answer_takes_the_option_that_says_it(self):
        options = '(one of ["Select...","Man","Woman (she/her)"])'
        self.assertEqual(answers(f"{options} Gender"), ["Woman (she/her)"])
        self.assertEqual(answers(f"{options} Are you transgender? Gender"), ["Man"])
        self.assertEqual(answers('(one of ["Not sure","No, never"]) Will you need sponsorship?'), ["No, never"])

    def test_a_question_nobody_saved_still_gets_an_answer(self):
        given = answers(
            '(select all that apply, one label per line from ["Rust (systems)","Go"]) Languages',
            "(text) How many zebras have you met?",
            "(long text) Why zebras?",
            "(location) Where are you?",
        )
        self.assertEqual(given[:2] + given[3:], ["Rust (systems)", "5", "Springfield, Illinois"])
        self.assertTrue(given[2])

    def test_a_second_try_gets_no_answer(self):
        self.assertEqual(
            answers(
                "(text) LinkedIn [entry failed: it stayed empty]",
                "(text) LinkedIn [retry: https://example.com]",
                '(text) Degree [saved answer: Text("Master"), reformat only]',
            ),
            [None] * 3,
        )

    def test_saved_answers_that_disagree_settle_nothing(self):
        self.assertEqual(answers("(yes or no) Are you authorized to work without sponsorship?"), [None])

    def test_lines_inside_a_title_are_no_questions_of_their_own(self):
        self.assertEqual(answers("(yes or no) Read this:\n1. (text) one\n3. (text) three", "(date) Start"), ["yes", "2027-02-01"])

    def test_a_request_it_cannot_read_is_an_error(self):
        with self.assertRaises(ValueError):
            reply_to("Hello")


if __name__ == "__main__":
    unittest.main()
