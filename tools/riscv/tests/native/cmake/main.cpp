// SPDX-License-Identifier: MPL-2.0
#include <iostream>

extern "C" int answer(void);

int main()
{
    const auto result = answer();
    std::cout << result << '\n';
    return result != 42 && result != 43;
}
