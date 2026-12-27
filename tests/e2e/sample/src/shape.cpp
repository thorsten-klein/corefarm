#include <cmath>

#include "util.h"

namespace {

struct Circle {
    double r;
    double area() const { return std::acos(-1.0) * r * r; }
};

} // namespace

extern "C" double circle_area(double r)
{
    return Circle{r}.area();
}
